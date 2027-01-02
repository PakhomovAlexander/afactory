//! A managed, direct provider turn can end without a usable AFL result.
//! Persist its terminal status and optional meter in the same transaction.
//! Bare Allowance records retain their existing unresolved-attempt meaning.
use super::*;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderStatus {
    /// The adapter confirmed no provider request bytes were sent.
    NotSent,
    /// Authority was unavailable before any request byte could leave.
    Blocked,
    Completed,
    Failed,
    Incomplete,
}

#[derive(Deserialize, Serialize)]
enum Version {
    #[serde(rename = "afl/provider-terminal@1")]
    V1,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Terminal {
    schema: Version,
    status: ProviderStatus,
    usage: Option<Allowance>,
}

impl Terminal {
    fn encode(&self) -> Result<String> {
        serde_json::to_string(self).map_err(|_| Error::Unrecognized)
    }
}

enum Failure {
    Ordinary(Allowance),
    Observed(Terminal),
}

fn charged(value: u64) -> i64 {
    // The complete unsigned amount is preserved in the typed observation.
    i64::try_from(value).unwrap_or(i64::MAX)
}

fn read(conn: &Connection, key: &EffectKey) -> Result<Option<Failure>> {
    let row = conn
        .query_row(
            "SELECT a.provider_failure_usage, a.usage_reported, a.cost_microusd, a.tokens,
                a.reserved_cost_microusd, a.reserved_tokens,
                a.launched = 1 AND a.watch_dispatched IS NULL AND a.remote_target IS NULL
                AND e.state = 'ambiguous' AND e.op_id = '@std/agent@1.run@1' AND e.run_id = a.run_id
         FROM operation_attempts a JOIN effects e USING(authority_id, effect_id)
         WHERE a.authority_id = ?1 AND a.effect_id = ?2 AND a.provider_failure_usage IS NOT NULL",
            params![key.authority_instance_id, key.effect_id],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, bool>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, i64>(5)?,
                    r.get::<_, bool>(6)?,
                ))
            },
        )
        .optional()?;
    let Some((raw, reported, cost, tokens, reserved_cost, reserved_tokens, local)) = row else {
        return Ok(None);
    };
    if let Ok(usage) = serde_json::from_str::<Allowance>(&raw) {
        return Ok(Some(Failure::Ordinary(usage)));
    }
    let terminal: Terminal = serde_json::from_str(&raw).map_err(|_| Error::Unrecognized)?;
    let expected = terminal
        .usage
        .map_or((reserved_cost, reserved_tokens), |amount| {
            (charged(amount.cost_microusd), charged(amount.tokens))
        });
    if !local
        || (matches!(
            terminal.status,
            ProviderStatus::NotSent | ProviderStatus::Blocked
        ) && terminal.usage.is_some())
        || terminal.encode()? != raw
        || reported != terminal.usage.is_some()
        || (cost, tokens) != expected
    {
        return Err(Error::Unrecognized);
    }
    Ok(Some(Failure::Observed(terminal)))
}

pub(super) fn confirmed(conn: &Connection, key: &EffectKey) -> Result<bool> {
    Ok(matches!(read(conn, key)?, Some(Failure::Observed(_))))
}

impl Store {
    pub(crate) fn record_provider_terminal(
        &mut self,
        key: &EffectKey,
        status: ProviderStatus,
        usage: Option<Allowance>,
    ) -> Result<()> {
        let raw = Terminal {
            schema: Version::V1,
            status,
            usage,
        }
        .encode()?;
        let tx = self.writer()?;
        // The effect itself cannot be replayed as completed. Only the
        // authenticated terminal observation settles its rejection.
        if tx.execute(
            "UPDATE effects SET state = 'ambiguous'
             WHERE authority_id = ?1 AND effect_id = ?2 AND op_id = '@std/agent@1.run@1'
               AND state = 'reserved'",
            params![key.authority_instance_id, key.effect_id],
        )? != 1 || tx.execute(
            "UPDATE operation_attempts SET provider_failure_usage = ?3,
                usage_reported = ?4, cost_microusd = coalesce(?5, reserved_cost_microusd),
                tokens = coalesce(?6, reserved_tokens)
             WHERE authority_id = ?1 AND effect_id = ?2 AND launched = 1 AND usage_reported = 0
               AND watch_dispatched IS NULL AND remote_target IS NULL AND provider_failure_usage IS NULL",
            params![key.authority_instance_id, key.effect_id, raw, usage.is_some(),
                usage.map(|u| charged(u.cost_microusd)), usage.map(|u| charged(u.tokens))],
        )? != 1 || !confirmed(&tx, key)? {
            return Err(Error::Conflict("provider terminal observation"));
        }
        tx.commit()?;
        Ok(())
    }

    /// A terminal attempt without a usable result. Missing usage is distinct
    /// from an explicit zero and never releases the reservation.
    pub fn provider_terminal(
        &self,
        key: &EffectKey,
    ) -> Result<Option<(ProviderStatus, Option<Allowance>)>> {
        Ok(match read(self.connection(), key)? {
            Some(Failure::Observed(observation)) => Some((observation.status, observation.usage)),
            _ => None,
        })
    }

    /// Usage actually observed for an ordinary failed attempt or a managed terminal.
    pub fn provider_failure_usage(&self, key: &EffectKey) -> Result<Option<Allowance>> {
        Ok(match read(self.connection(), key)? {
            Some(Failure::Ordinary(usage)) => Some(usage),
            Some(Failure::Observed(observation)) => observation.usage,
            None => None,
        })
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use super::*;
    use tempfile::TempDir;

    const LIMIT: Allowance = Allowance {
        cost_microusd: 500,
        tokens: 100,
    };

    fn launch(dir: &TempDir) -> (Store, EffectRequest) {
        let mut store = create_fixture(dir, "provider.sqlite").unwrap();
        let effect = EffectRequest {
            key: EffectKey {
                authority_instance_id: "provider".into(),
                effect_id: "one".into(),
            },
            run_id: "run-test".into(),
            frame: FrameKey::new("fk1:response").unwrap(),
            idempotency_key: "one".into(),
            consumer: ConsumerBinding {
                op_id: "@std/agent@1.run@1".into(),
                args_jcs: b"{}".to_vec(),
            },
        };
        store
            .record_run(
                &effect.run_id,
                &RunHeader {
                    pin_digest: "fixture-pin".into(),
                    bytes: b"fixture".to_vec(),
                },
            )
            .unwrap();
        assert_eq!(
            store
                .reserve_operation(
                    &effect,
                    AttemptBudget {
                        attempt: LIMIT,
                        run: LIMIT
                    }
                )
                .unwrap(),
            Reservation::Send
        );
        assert!(store.claim_operation_launch(&effect.key, None).unwrap());
        (store, effect)
    }

    #[test]
    fn terminal_status_and_usage_are_atomic_and_cannot_be_settled_again() {
        for (status, usage) in [
            (ProviderStatus::NotSent, None),
            (ProviderStatus::Blocked, None),
            (ProviderStatus::Completed, None),
            (
                ProviderStatus::Completed,
                Some(Allowance {
                    cost_microusd: 148,
                    tokens: 52,
                }),
            ),
            (
                ProviderStatus::Completed,
                Some(Allowance {
                    cost_microusd: 0,
                    tokens: 0,
                }),
            ),
            (
                ProviderStatus::Failed,
                Some(Allowance {
                    cost_microusd: 148,
                    tokens: 52,
                }),
            ),
            (
                ProviderStatus::Incomplete,
                Some(Allowance {
                    cost_microusd: 0,
                    tokens: 0,
                }),
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let (mut store, effect) = launch(&dir);
            let key = &effect.key;
            assert_eq!(store.provider_terminal(key).unwrap(), None);
            store.record_provider_terminal(key, status, usage).unwrap();
            let observed = store
                .connection()
                .query_row(
                    "SELECT usage_reported, cost_microusd, tokens FROM operation_attempts",
                    [],
                    |r| {
                        Ok((
                            r.get::<_, bool>(0)?,
                            r.get::<_, i64>(1)?,
                            r.get::<_, i64>(2)?,
                        ))
                    },
                )
                .unwrap();
            let charge = usage.unwrap_or(LIMIT);
            assert_eq!(
                observed,
                (
                    usage.is_some(),
                    i64::try_from(charge.cost_microusd).unwrap(),
                    i64::try_from(charge.tokens).unwrap()
                )
            );
            assert!(
                store
                    .record_provider_terminal(key, ProviderStatus::Failed, None)
                    .is_err()
            );
            assert!(store.record_provider_failure(key, LIMIT).is_err());
            assert!(
                store
                    .complete_operation(&effect, b"{}".to_vec(), None)
                    .is_err()
            );
            assert_eq!(store.provider_terminal(key).unwrap(), Some((status, usage)));
            assert_eq!(store.provider_failure_usage(key).unwrap(), usage);
        }
    }

    #[test]
    fn untransmitted_attempts_cannot_invent_a_meter() {
        let dir = tempfile::tempdir().unwrap();
        let (mut store, effect) = launch(&dir);
        for status in [ProviderStatus::NotSent, ProviderStatus::Blocked] {
            assert!(
                store
                    .record_provider_terminal(
                        &effect.key,
                        status,
                        Some(Allowance {
                            cost_microusd: 0,
                            tokens: 0
                        })
                    )
                    .is_err()
            );
            assert_eq!(store.provider_terminal(&effect.key).unwrap(), None);
        }
    }

    #[test]
    fn ordinary_usage_and_lost_reply_never_fabricate_terminal_observations() {
        let dir = tempfile::tempdir().unwrap();
        let (mut store, effect) = launch(&dir);
        store.note_unknown(&effect.key).unwrap();
        assert_eq!(store.provider_terminal(&effect.key).unwrap(), None);
        assert_eq!(store.provider_failure_usage(&effect.key).unwrap(), None);
        store.record_provider_failure(&effect.key, LIMIT).unwrap();
        assert_eq!(store.provider_terminal(&effect.key).unwrap(), None);
        assert_eq!(
            store.provider_failure_usage(&effect.key).unwrap(),
            Some(LIMIT)
        );
    }

    #[test]
    fn malformed_or_conflicting_terminal_metadata_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let (mut store, effect) = launch(&dir);
        store
            .record_provider_terminal(&effect.key, ProviderStatus::Completed, None)
            .unwrap();
        for document in [
            r#"{"schema":"afl/provider-terminal@1","status":"completed"}"#,
            r#"{"schema":"afl/provider-terminal@2","status":"completed","usage":null}"#,
            r#"{"schema":"afl/provider-terminal@1","status":"failed","usage":null,"tokens":3}"#,
            r#"{"schema":"afl/provider-terminal@1","status":"completed","usage":{"cost_microusd":0,"tokens":0}}"#,
        ] {
            store
                .connection()
                .execute(
                    "UPDATE operation_attempts SET provider_failure_usage=?1",
                    [document],
                )
                .unwrap();
            assert!(matches!(
                store.provider_terminal(&effect.key),
                Err(Error::Unrecognized)
            ));
            assert!(matches!(
                store.provider_failure_usage(&effect.key),
                Err(Error::Unrecognized)
            ));
        }
    }
}
