use super::*;
use crate::cluster::ant::{Occurrence, Outcome, Proof, Registration};
use af_scenario::{
    schedule::AntMode,
    state::{Cancellation, Run, Status},
};

type Work = Option<(Occurrence, Run)>;

impl Client<'_> {
    fn ant_key(&self, id: &str) -> String {
        self.profile.key(&format!("ants/{id}"))
    }

    fn occurrence_key(&self, item: &Occurrence) -> String {
        self.profile.key(&format!("ant-occurrences/{}", item.id))
    }

    fn child_key(&self, item: &Occurrence) -> String {
        self.profile.key(&format!("ant-runs/{}", item.id))
    }

    fn ant_read(
        &self,
        key: &str,
        id: &str,
        extra: Vec<Value>,
    ) -> Result<(Vec<Range>, Option<Registration>)> {
        let (_, rows) = self.read(
            [
                range(&self.profile.key("identity")),
                range(&self.profile.key("capacity")),
                range(key),
            ]
            .into_iter()
            .chain(extra)
            .chain(std::iter::once(self.mac_epoch_range()))
            .collect(),
        )?;
        self.authority(&rows)?;
        let record = one(&rows[2], key)?
            .map(|row| {
                let record: Registration = row.decode()?;
                if !record.validate(self.profile, id) {
                    return Err(Failure::InvalidResponse);
                }
                Ok(record)
            })
            .transpose()?;
        Ok((rows, record))
    }

    fn ant_commit(
        &self,
        rows: &[Range],
        key: &str,
        record: &Registration,
        mut checks: Vec<Value>,
        mut writes: Vec<Value>,
    ) -> Result<bool> {
        let identity = self.profile.key("identity");
        checks.extend([
            compare(&identity, one(&rows[0], &identity)?),
            compare(key, one(&rows[2], key)?),
        ]);
        writes.push(ant_put(key, record)?);
        Ok(self.write(checks, writes)?.is_some())
    }

    pub(in crate::cluster) fn ant_ids(&self) -> Result<Vec<String>> {
        let prefix = self.profile.key("ants/");
        let mut request = range_prefix(&prefix, MAX_SLOTS);
        request["request_range"]["keys_only"] = json!(true);
        let (_, rows) = self.read(vec![
            range(&self.profile.key("identity")),
            range(&self.profile.key("capacity")),
            request,
            self.mac_epoch_range(),
        ])?;
        self.authority(&rows)?;
        rows[2]
            .kvs
            .iter()
            .map(|row| {
                let key = row.key()?;
                let id = key.strip_prefix(&prefix).ok_or(Failure::InvalidResponse)?;
                af_scenario::contract::name(id).map_err(|_| Failure::InvalidResponse)?;
                Ok(id.to_owned())
            })
            .collect()
    }

    pub(in crate::cluster) fn ant_show(&self, id: &str) -> Result<Registration> {
        self.ant_read(&self.ant_key(id), id, vec![])?
            .1
            .ok_or(Failure::InvalidInput)
    }

    pub(in crate::cluster) fn ant_occurrence(
        &self,
        id: &str,
        occurrence: &str,
    ) -> Result<Occurrence> {
        let key = self.profile.key(&format!("ant-occurrences/{occurrence}"));
        let (rows, current) = self.ant_read(&self.ant_key(id), id, vec![range(&key)])?;
        let record = current.ok_or(Failure::InvalidInput)?;
        let result: Occurrence = one(&rows[3], &key)?
            .ok_or(Failure::InvalidInput)?
            .decode()?;
        if result.id != occurrence
            || !result.valid(&record.ant_incarnation, record.schedule_generation)
        {
            return Err(Failure::InvalidResponse);
        }
        Ok(result)
    }

    pub(in crate::cluster) fn ant_add(
        &self,
        id: &str,
        record: &Registration,
    ) -> Result<Registration> {
        self.ant_update(id, |current| match current {
            Some(old) if old.confirmation == record.confirmation => Ok(None),
            Some(_) => Err(Failure::Conflict),
            None => Ok(Some(record.clone())),
        })
    }

    pub(in crate::cluster) fn ant_replace(
        &self,
        id: &str,
        predecessor: &str,
        proposed: &Registration,
    ) -> Result<Registration> {
        self.ant_update(id, |current| {
            let old = current.ok_or(Failure::InvalidInput)?;
            if old.confirmation == proposed.confirmation {
                return Ok(None);
            }
            if old.confirmation != predecessor {
                return Err(Failure::Conflict);
            }
            if old.active.is_some() {
                return Err(Failure::AntBusy);
            }
            let proof = proposed.cutover.ok_or(Failure::InvalidInput)?;
            let mut new = proposed.clone();
            new.last_clock_from(old, proof)?;
            new.recent.clone_from(&old.recent);
            new.previous_cursor = Some(old.cursor);
            Ok(Some(new))
        })
    }

    pub(in crate::cluster) fn ant_change(
        &self,
        id: &str,
        confirmation: &str,
        mode: AntMode,
        proof: Option<Proof>,
    ) -> Result<Registration> {
        self.ant_update(id, |current| {
            let old = current.ok_or(Failure::InvalidInput)?;
            if old.confirmation != confirmation {
                return Err(Failure::Conflict);
            }
            if old.mode == mode {
                return Ok(None);
            }
            let mut new = old.clone();
            new.change(mode, proof)?;
            Ok(Some(new))
        })
    }

    fn ant_update(
        &self,
        id: &str,
        update: impl Fn(Option<&Registration>) -> Result<Option<Registration>>,
    ) -> Result<Registration> {
        let key = self.ant_key(id);
        for _ in 0..4 {
            let (rows, current) = self.ant_read(&key, id, vec![])?;
            let Some(next) = update(current.as_ref())? else {
                return current.ok_or(Failure::InvalidInput);
            };
            if !next.validate(self.profile, id) {
                return Err(Failure::InvalidInput);
            }
            let mut checks = Vec::new();
            let mut writes = Vec::new();
            if current
                .as_ref()
                .is_none_or(|old| old.schedule_generation != next.schedule_generation)
            {
                let binding = self.profile.key(&format!(
                    "ant-generations/{}/{}",
                    next.ant_incarnation, next.schedule_generation
                ));
                checks.push(compare(&binding, None));
                writes.push(ant_put(&binding, &next)?);
            }
            if self.ant_commit(&rows, &key, &next, checks, writes)? {
                return Ok(next);
            }
        }
        Err(Failure::Conflict)
    }

    pub(in crate::cluster) fn ant_tick(
        &self,
        id: &str,
        confirmation: &str,
        proof: Proof,
    ) -> Result<(Registration, Work)> {
        let key = self.ant_key(id);
        for _ in 0..4 {
            let (rows, record) = self.ant_read(&key, id, vec![])?;
            let old = record.ok_or(Failure::InvalidInput)?;
            if old.confirmation != confirmation {
                return Err(Failure::Conflict);
            }
            let mut next = old.clone();
            let Some((item, run)) = next.due(proof)? else {
                return self.ant_work(id, old);
            };
            let item_key = self.occurrence_key(&item);
            let mut checks = vec![compare(&item_key, None)];
            let mut writes = vec![ant_put(&item_key, &item)?];
            if let Some(run) = &run {
                next.active = Some(item.clone());
                let child_key = self.child_key(&item);
                checks.push(compare(&child_key, None));
                writes.push(ant_put(&child_key, run)?);
            }
            next.remember(item.clone());
            if self.ant_commit(&rows, &key, &next, checks, writes)? {
                return match run {
                    Some(run) => Ok((next, Some((item, run)))),
                    None => self.ant_work(id, next),
                };
            }
        }
        Err(Failure::Conflict)
    }

    fn ant_work(&self, id: &str, old: Registration) -> Result<(Registration, Work)> {
        let Some(item) = old.active else {
            return Ok((old, None));
        };
        let (rows, current) = self.ant_read(
            &self.ant_key(id),
            id,
            vec![
                range(&self.occurrence_key(&item)),
                range(&self.child_key(&item)),
            ],
        )?;
        let record = current.ok_or(Failure::InvalidInput)?;
        if record.active.as_ref() != Some(&item) {
            return Ok((record, None));
        }
        let run = self.ant_child(&rows, &record, &item)?;
        Ok((record, Some((item, run))))
    }

    fn ant_child(&self, rows: &[Range], record: &Registration, item: &Occurrence) -> Result<Run> {
        let stored = one(&rows[3], &self.occurrence_key(item))?.ok_or(Failure::InvalidResponse)?;
        stored.immutable()?;
        let run_row = one(&rows[4], &self.child_key(item))?.ok_or(Failure::InvalidResponse)?;
        run_row.immutable()?;
        let run: Run = run_row.decode()?;
        if stored.create_revision != run_row.create_revision
            || stored.decode::<Occurrence>()? != *item
            || !run.status.active()
            || !record.validates_run(item, &run)
        {
            return Err(Failure::InvalidResponse);
        }
        Ok(run)
    }

    pub(in crate::cluster) fn ant_authorize(&self, id: &str, item: &Occurrence) -> Result<()> {
        let (rows, record) = self.ant_read(
            &self.ant_key(id),
            id,
            vec![
                range(&self.occurrence_key(item)),
                range(&self.child_key(item)),
            ],
        )?;
        let record = record.ok_or(Failure::Unauthorized)?;
        if record.mode != AntMode::Enabled || record.active.as_ref() != Some(item) {
            return Err(Failure::Unauthorized);
        }
        self.ant_child(&rows, &record, item)?;
        Ok(())
    }

    pub(in crate::cluster) fn ant_cancel(
        &self,
        id: &str,
        occurrence: &str,
        reason: &str,
    ) -> Result<Registration> {
        let (_, work) = self.ant_work(id, self.ant_show(id)?)?;
        if let Some((item, mut run)) = work.filter(|(item, _)| item.id == occurrence) {
            run.status = Status::Cancelled;
            run.waiting = None;
            run.cancellation = Some(Cancellation {
                requested_unix_ms: run.updated_unix_ms,
                reason: reason.into(),
                child_requests: Default::default(),
            });
            self.ant_settle(id, &item, &run)?;
        }
        // A cancelled child can be acknowledged again after reply loss. Never cancel a
        // later child merely because it became the active one in the meantime.
        if self.ant_occurrence(id, occurrence)?.outcome != Outcome::Cancelled {
            return Err(Failure::Conflict);
        }
        self.ant_show(id)
    }

    pub(in crate::cluster) fn ant_settle(
        &self,
        id: &str,
        item: &Occurrence,
        run: &Run,
    ) -> Result<Registration> {
        let key = self.ant_key(id);
        let item_key = self.occurrence_key(item);
        let child_key = self.child_key(item);
        for _ in 0..4 {
            let (rows, record) =
                self.ant_read(&key, id, vec![range(&item_key), range(&child_key)])?;
            let mut record = record.ok_or(Failure::InvalidInput)?;
            if record.active.as_ref() != Some(item) {
                // Another controller settled this exact child. Its data-plane receipt owns
                // the result, even if our acknowledgement or collection reply was lost.
                let saved = one(&rows[3], &item_key)?
                    .ok_or(Failure::InvalidResponse)?
                    .decode::<Occurrence>()?;
                let mut expected = item.clone();
                expected.outcome = saved.outcome;
                if saved != expected
                    || !matches!(
                        saved.outcome,
                        Outcome::Succeeded | Outcome::Failed | Outcome::Cancelled
                    )
                {
                    return Err(Failure::InvalidResponse);
                }
                return Ok(record);
            }
            let earlier = self.ant_child(&rows, &record, item)?;
            if !record.validates_run(item, run) || run.created_unix_ms != earlier.created_unix_ms {
                return Err(Failure::InvalidInput);
            }
            let mut settled = item.clone();
            settled.outcome = match run.status {
                Status::Succeeded => Outcome::Succeeded,
                Status::Failed => Outcome::Failed,
                Status::Cancelled => Outcome::Cancelled,
                _ => return Err(Failure::InvalidInput),
            };
            record.active = None;
            record.remember(settled.clone());
            if self.ant_commit(
                &rows,
                &key,
                &record,
                vec![
                    compare(&item_key, one(&rows[3], &item_key)?),
                    compare(&child_key, one(&rows[4], &child_key)?),
                ],
                vec![ant_put(&item_key, &settled)?, ant_put(&child_key, run)?],
            )? {
                return Ok(record);
            }
        }
        Err(Failure::Conflict)
    }
}

fn ant_put(key: &str, value: &impl Serialize) -> Result<Value> {
    let bytes = serde_json::to_vec(value).map_err(|_| Failure::InvalidInput)?;
    // Bound paired reads well below the gateway limit, including base64 expansion.
    if bytes.len() > 128 * 1024 {
        return Err(Failure::BoundsExceeded);
    }
    Ok(json!({"request_put": {"key": base64(key), "value": STANDARD.encode(bytes)}}))
}
