//! Durable linearizable `KeyValue<K, V>` and `EventLog<T>` Memory operations
//! backed by `afl/store@38`.

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use sha2::{Digest, Sha256};

use super::{Error, FrameKey, Result, Store};

/// Domain-separated SHA-256 tenant/scope key (`sha256:<64 hex>`).
#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
#[serde(try_from = "String")]
pub struct MemoryScopeKey(String);

impl MemoryScopeKey {
    /// Derives a run-isolated scope key (`scope: run`).
    pub fn for_run(run_id: &str) -> Result<Self> {
        if run_id.is_empty() {
            return Err(Error::Invalid("memory run scope"));
        }
        let mut hasher = Sha256::new();
        hasher.update(b"afl/memory-scope/run@1\0");
        hasher.update(run_id.as_bytes());
        Ok(Self(format!("sha256:{}", hex_lower(&hasher.finalize()))))
    }

    /// Derives a tenant-isolated cross-run entity scope key (`scope: entity(...)`).
    ///
    /// Length-prefixing `tenant` prevents boundary collisions between tenants and
    /// entity payload bytes, and the domain tag prevents collisions with `for_run`.
    pub fn for_entity(tenant: &str, entity_jcs: &[u8]) -> Result<Self> {
        if tenant.is_empty() || entity_jcs.is_empty() {
            return Err(Error::Invalid("memory entity scope"));
        }
        let mut hasher = Sha256::new();
        hasher.update(b"afl/memory-scope/entity@1\0");
        hasher.update((tenant.len() as u64).to_be_bytes());
        hasher.update(tenant.as_bytes());
        hasher.update((entity_jcs.len() as u64).to_be_bytes());
        hasher.update(entity_jcs);
        Ok(Self(format!("sha256:{}", hex_lower(&hasher.finalize()))))
    }

    /// Validates an already-formatted `sha256:<64 lowercase hex>` scope key.
    pub fn parse(value: impl Into<String>) -> Result<Self> {
        let value = value.into();
        let Some(hex) = value.strip_prefix("sha256:") else {
            return Err(Error::Invalid("memory scope key"));
        };
        if hex.len() != 64 || !hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            return Err(Error::Invalid("memory scope key"));
        }
        Ok(Self(value))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for MemoryScopeKey {
    type Error = Error;

    fn try_from(value: String) -> Result<Self> {
        Self::parse(value)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KvEntry {
    pub value: Vec<u8>,
    pub version: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CasPutRequest<'a> {
    pub run_id: &'a str,
    pub scope: &'a MemoryScopeKey,
    pub memory_name: &'a str,
    pub idempotency_key: &'a str,
    pub key: &'a [u8],
    pub expected_version: u64,
    pub value: &'a [u8],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CasPutResult {
    pub committed: bool,
    pub version: u64,
    pub replayed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventLogAppend<'a> {
    pub run_id: &'a str,
    pub scope: &'a MemoryScopeKey,
    pub memory_name: &'a str,
    pub idempotency_key: &'a str,
    pub join_barrier_epoch: u64,
    pub canonical_frame_key: &'a FrameKey,
    pub local_seq: u64,
    pub payload: &'a [u8],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventLogEntry {
    pub seq: u64,
    pub join_barrier_epoch: u64,
    pub canonical_frame_key: FrameKey,
    pub local_seq: u64,
    pub payload: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventLogAppendResult {
    pub seq: u64,
    pub replayed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BarrierKvPut {
    pub run_id: String,
    pub idempotency_key: String,
    pub scope: MemoryScopeKey,
    pub memory_name: String,
    pub canonical_frame_key: FrameKey,
    pub local_seq: u64,
    pub key: Vec<u8>,
    pub value: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BarrierEventAppend {
    pub run_id: String,
    pub scope: MemoryScopeKey,
    pub memory_name: String,
    pub idempotency_key: String,
    pub join_barrier_epoch: u64,
    pub canonical_frame_key: FrameKey,
    pub local_seq: u64,
    pub payload: Vec<u8>,
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BarrierOutbox {
    pub kv_puts: Vec<BarrierKvPut>,
    pub event_appends: Vec<BarrierEventAppend>,
}

impl Store {
    /// Persists or verifies the type and trust contract for `(scope, memory_name)`.
    ///
    /// Fails closed with `Error::Conflict` if a different workflow declares the same
    /// durable Memory identity with an incompatible kind, key/value type, or `min_trust`.
    pub fn bind_memory_contract(
        &mut self,
        scope: &MemoryScopeKey,
        memory_name: &str,
        contract_jcs: &[u8],
    ) -> Result<()> {
        validate_memory_name(memory_name)?;
        if contract_jcs.is_empty() {
            return Err(Error::Invalid("memory contract"));
        }
        let tx = self.writer()?;
        if let Some(existing) = tx
            .query_row(
                "SELECT value FROM memory_store
                 WHERE kind = 'contract' AND scope_key = ?1 AND memory_name = ?2
                   AND run_key = '' AND seq = 0 AND entry_key = X'636f6e7472616374'",
                params![scope.as_str(), memory_name],
                |row| row.get::<_, Vec<u8>>(0),
            )
            .optional()?
        {
            if existing != contract_jcs {
                return Err(Error::Conflict("memory contract mismatch"));
            }
            tx.commit()?;
            return Ok(());
        }
        tx.execute(
            "INSERT INTO memory_store
             (kind, scope_key, memory_name, run_key, seq, entry_key, value, version, join_barrier_epoch, canonical_frame_key, local_seq, run_id, meta)
             VALUES ('contract', ?1, ?2, '', 0, X'636f6e7472616374', ?3, 1, 0, NULL, 0, NULL, '')",
            params![scope.as_str(), memory_name, contract_jcs],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Reads the current value and version from a `KeyValue<K, V>` Memory table.
    pub fn memory_kv_get(
        &self,
        scope: &MemoryScopeKey,
        memory_name: &str,
        key: &[u8],
    ) -> Result<Option<KvEntry>> {
        validate_memory_name(memory_name)?;
        read_kv(self.connection(), scope, memory_name, key)
    }

    /// Reads all current entries from a `KeyValue<K, V>` Memory table in
    /// deterministic `entry_key` ascending order.
    pub fn memory_kv_entries(
        &self,
        scope: &MemoryScopeKey,
        memory_name: &str,
    ) -> Result<Vec<(Vec<u8>, KvEntry)>> {
        validate_memory_name(memory_name)?;
        let mut stmt = self.connection().prepare(
            "SELECT entry_key, value, version FROM memory_store
             WHERE kind = 'kv' AND scope_key = ?1 AND memory_name = ?2
               AND run_key = '' AND seq = 0
             ORDER BY entry_key ASC",
        )?;
        let rows = stmt.query_map(params![scope.as_str(), memory_name], |row| {
            Ok((
                row.get::<_, Vec<u8>>(0)?,
                row.get::<_, Vec<u8>>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })?;
        let mut entries = Vec::new();
        for row in rows {
            let (key, value, version) = row?;
            let version = u64::try_from(version).map_err(|_| Error::Unrecognized)?;
            entries.push((key, KvEntry { value, version }));
        }
        Ok(entries)
    }

    /// Streams entries from a `KeyValue<K, V>` Memory table in deterministic
    /// `entry_key` ascending order, aborting immediately with
    /// [`Error::BudgetExceeded`] the instant the accumulated serialized JSON
    /// entry byte size exceeds `max_bytes`.
    pub fn memory_kv_entries_bounded(
        &self,
        scope: &MemoryScopeKey,
        memory_name: &str,
        max_bytes: usize,
    ) -> Result<Vec<(Vec<u8>, KvEntry)>> {
        validate_memory_name(memory_name)?;
        let mut stmt = self.connection().prepare(
            "SELECT LENGTH(entry_key), LENGTH(value), version, entry_key, value
             FROM memory_store
             WHERE kind = 'kv' AND scope_key = ?1 AND memory_name = ?2
               AND run_key = '' AND seq = 0
             ORDER BY entry_key ASC",
        )?;
        let mut rows = stmt.query(params![scope.as_str(), memory_name])?;
        let mut entries = Vec::new();
        let mut used_bytes: usize = 0;
        while let Some(row) = rows.next()? {
            let key_len =
                usize::try_from(row.get::<_, i64>(0)?).map_err(|_| Error::Unrecognized)?;
            let val_len =
                usize::try_from(row.get::<_, i64>(1)?).map_err(|_| Error::Unrecognized)?;
            let version = u64::try_from(row.get::<_, i64>(2)?).map_err(|_| Error::Unrecognized)?;
            // Exact JSON entry bytes: {"key":<k>,"value":<v>,"version":<ver>} (+ leading comma)
            let entry_bytes = 28usize
                .checked_add(key_len)
                .and_then(|n| n.checked_add(val_len))
                .and_then(|n| n.checked_add(decimal_digits(version)))
                .and_then(|n| n.checked_add(usize::from(!entries.is_empty())))
                .ok_or(Error::BudgetExceeded)?;
            used_bytes = used_bytes
                .checked_add(entry_bytes)
                .ok_or(Error::BudgetExceeded)?;
            if used_bytes > max_bytes {
                return Err(Error::BudgetExceeded);
            }
            let key: Vec<u8> = row.get(3)?;
            let value: Vec<u8> = row.get(4)?;
            entries.push((key, KvEntry { value, version }));
        }
        Ok(entries)
    }

    /// Durably allocates or replays a monotonic join-barrier epoch (`>= 1`) for
    /// `(run_id, barrier_frame_key)` so resume always observes the exact original epoch.
    pub fn allocate_barrier_epoch(
        &mut self,
        run_id: &str,
        barrier_frame_key: &FrameKey,
    ) -> Result<u64> {
        if run_id.is_empty() {
            return Err(Error::Invalid("barrier epoch run_id"));
        }
        let scope = MemoryScopeKey::for_run(run_id)?;
        let tx = self.writer()?;
        if let Some(existing) = tx
            .query_row(
                "SELECT version FROM memory_store
                 WHERE kind = 'barrier_epoch' AND scope_key = ?1 AND memory_name = '$barrier'
                   AND run_key = ?2 AND seq = 0 AND entry_key = ?3",
                params![
                    scope.as_str(),
                    run_id,
                    barrier_frame_key.as_str().as_bytes()
                ],
                |row| row.get::<_, i64>(0),
            )
            .optional()?
        {
            tx.commit()?;
            return u64::try_from(existing).map_err(|_| Error::Unrecognized);
        }
        let max_epoch: i64 = tx.query_row(
            "SELECT COALESCE(MAX(version), 0) FROM memory_store
             WHERE kind = 'barrier_epoch' AND scope_key = ?1 AND memory_name = '$barrier'
               AND run_key = ?2",
            params![scope.as_str(), run_id],
            |row| row.get(0),
        )?;
        let next = u64::try_from(max_epoch)
            .map_err(|_| Error::Unrecognized)?
            .checked_add(1)
            .ok_or(Error::Invalid("barrier epoch overflow"))?;
        let next_i64 = i64::try_from(next).map_err(|_| Error::Invalid("barrier epoch overflow"))?;
        tx.execute(
            "INSERT INTO memory_store
             (kind, scope_key, memory_name, run_key, seq, entry_key, value, version, join_barrier_epoch, canonical_frame_key, local_seq, run_id, meta)
             VALUES ('barrier_epoch', ?1, '$barrier', ?2, 0, ?3, X'', ?4, 0, ?5, 0, ?2, '')",
            params![
                scope.as_str(),
                run_id,
                barrier_frame_key.as_str().as_bytes(),
                next_i64,
                barrier_frame_key.as_str(),
            ],
        )?;
        tx.commit()?;
        self.observe(run_id, super::RunCommit::Barrier(barrier_frame_key));
        Ok(next)
    }

    /// Performs an idempotent linearizable blind `put` on a `KeyValue<K, V>` Memory table,
    /// returning the committed monotonic version (`>= 1`) and replaying the exact version
    /// on retry without incrementing the version a second time.
    pub fn memory_kv_put_idempotent(
        &mut self,
        run_id: &str,
        scope: &MemoryScopeKey,
        memory_name: &str,
        idempotency_key: &str,
        key: &[u8],
        value: &[u8],
    ) -> Result<u64> {
        validate_memory_name(memory_name)?;
        let tx = self.writer()?;
        let version =
            apply_kv_put_idempotent(&tx, run_id, scope, memory_name, idempotency_key, key, value)?;
        tx.commit()?;
        Ok(version)
    }

    /// Performs a linearizable blind `put` on a `KeyValue<K, V>` Memory table,
    /// returning the newly committed monotonic version (`>= 1`).
    pub fn memory_kv_put(
        &mut self,
        scope: &MemoryScopeKey,
        memory_name: &str,
        key: &[u8],
        value: &[u8],
    ) -> Result<u64> {
        validate_memory_name(memory_name)?;
        let tx = self.writer()?;
        let version = apply_kv_put(&tx, scope, memory_name, key, value)?;
        tx.commit()?;
        Ok(version)
    }

    /// Performs an atomic compare-and-swap `cas_put` on a `KeyValue<K, V>` Memory
    /// table.
    ///
    /// Inspects the per-run `E_idem` ledger **before** evaluating the CAS version
    /// precondition so a crash-after-commit replay returns the exact prior committed
    /// result without a spurious version conflict.
    pub fn memory_kv_cas_put(&mut self, request: &CasPutRequest<'_>) -> Result<CasPutResult> {
        validate_memory_name(request.memory_name)?;
        if request.run_id.is_empty() {
            return Err(Error::Invalid("memory cas_put run_id"));
        }
        if request.idempotency_key.is_empty() {
            return Err(Error::Invalid("memory cas_put idempotency key"));
        }
        let digest = cas_request_digest(request.key, request.expected_version, request.value);
        let tx = self.writer()?;

        // 1. Replay prior committed E_idem result BEFORE checking CAS precondition.
        if let Some((saved_key, saved_digest, committed, version)) = tx
            .query_row(
                "SELECT value, meta, join_barrier_epoch, version
                 FROM memory_store
                 WHERE kind = 'idem_cas' AND scope_key = ?1 AND memory_name = ?2
                   AND run_key = ?3 AND seq = 0 AND entry_key = ?4",
                params![
                    request.scope.as_str(),
                    request.memory_name,
                    request.run_id,
                    request.idempotency_key.as_bytes()
                ],
                |row| {
                    Ok((
                        row.get::<_, Vec<u8>>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, i64>(3)?,
                    ))
                },
            )
            .optional()?
        {
            if saved_key != request.key || saved_digest != digest {
                return Err(Error::Conflict("memory cas_put idempotency key"));
            }
            let version = u64::try_from(version).map_err(|_| Error::Unrecognized)?;
            return Ok(CasPutResult {
                committed: committed != 0,
                version,
                replayed: true,
            });
        }

        // 2. Evaluate CAS version precondition against current durable state.
        let current_version = read_kv(&tx, request.scope, request.memory_name, request.key)?
            .map_or(0, |entry| entry.version);
        let (committed, new_version) = if current_version == request.expected_version {
            let next = current_version
                .checked_add(1)
                .ok_or(Error::Invalid("memory version overflow"))?;
            let next_i64 =
                i64::try_from(next).map_err(|_| Error::Invalid("memory version overflow"))?;
            tx.execute(
                "INSERT INTO memory_store
                 (kind, scope_key, memory_name, run_key, seq, entry_key, value, version, join_barrier_epoch, canonical_frame_key, local_seq, run_id, meta)
                 VALUES ('kv', ?1, ?2, '', 0, ?3, ?4, ?5, 0, NULL, 0, NULL, '')
                 ON CONFLICT (kind, scope_key, memory_name, run_key, seq, entry_key)
                 DO UPDATE SET value = excluded.value, version = excluded.version",
                params![
                    request.scope.as_str(),
                    request.memory_name,
                    request.key,
                    request.value,
                    next_i64
                ],
            )?;
            (true, next)
        } else {
            (false, current_version)
        };

        let new_version_i64 =
            i64::try_from(new_version).map_err(|_| Error::Invalid("memory version overflow"))?;
        tx.execute(
            "INSERT INTO memory_store
             (kind, scope_key, memory_name, run_key, seq, entry_key, value, version, join_barrier_epoch, canonical_frame_key, local_seq, run_id, meta)
             VALUES ('idem_cas', ?1, ?2, ?3, 0, ?4, ?5, ?6, ?7, NULL, 0, ?3, ?8)",
            params![
                request.scope.as_str(),
                request.memory_name,
                request.run_id,
                request.idempotency_key.as_bytes(),
                request.key,
                new_version_i64,
                i64::from(committed),
                digest
            ],
        )?;
        tx.commit()?;
        Ok(CasPutResult {
            committed,
            version: new_version,
            replayed: false,
        })
    }

    /// Appends a single entry to an `EventLog<T>` Memory table with per-run `E_idem`
    /// deduplication.
    pub fn memory_event_log_append(
        &mut self,
        entry: &EventLogAppend<'_>,
    ) -> Result<EventLogAppendResult> {
        let tx = self.writer()?;
        let result = apply_event_append(&tx, entry)?;
        tx.commit()?;
        self.projected_event_result(entry, result)
    }

    /// Returns up to `limit` most recent entries of an `EventLog<T>` Memory table in
    /// chronological `seq` order.
    pub fn memory_event_log_recent(
        &self,
        scope: &MemoryScopeKey,
        memory_name: &str,
        limit: usize,
    ) -> Result<Vec<EventLogEntry>> {
        validate_memory_name(memory_name)?;
        if limit == 0 {
            return Ok(Vec::new());
        }
        let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);
        let mut stmt = self.connection().prepare(
            "SELECT seq, join_barrier_epoch, canonical_frame_key, local_seq, value
             FROM (
                 SELECT seq, join_barrier_epoch, canonical_frame_key, local_seq, value
                 FROM memory_store
                 WHERE kind = 'event_log' AND scope_key = ?1 AND memory_name = ?2 AND run_key = ''
                 ORDER BY seq DESC
                 LIMIT ?3
             )
             ORDER BY seq ASC",
        )?;
        let rows = stmt.query_map(
            params![scope.as_str(), memory_name, limit_i64],
            decode_event,
        )?;
        let mut entries = Vec::new();
        for row in rows {
            entries.push(row??);
        }
        Ok(entries)
    }

    /// Returns all entries of an `EventLog<T>` Memory table in linearizable
    /// committed `seq` order (concurrent barrier commits already assign `seq` in
    /// canonical `(join_barrier_epoch, canonical_frame_key, local_seq)` order).
    pub fn memory_event_log_ordered(
        &self,
        scope: &MemoryScopeKey,
        memory_name: &str,
    ) -> Result<Vec<EventLogEntry>> {
        validate_memory_name(memory_name)?;
        let mut stmt = self.connection().prepare(
            "SELECT seq, join_barrier_epoch, canonical_frame_key, local_seq, value
             FROM memory_store
             WHERE kind = 'event_log' AND scope_key = ?1 AND memory_name = ?2 AND run_key = ''
             ORDER BY seq ASC",
        )?;
        let rows = stmt.query_map(params![scope.as_str(), memory_name], decode_event)?;
        let mut entries = Vec::new();
        for row in rows {
            entries.push(row??);
        }
        Ok(entries)
    }

    /// Streams entries of an `EventLog<T>` Memory table in linearizable
    /// committed `seq` order, aborting immediately with
    /// [`Error::BudgetExceeded`] the instant the accumulated serialized JSON
    /// entry byte size exceeds `max_bytes`.
    pub fn memory_event_log_ordered_bounded(
        &self,
        scope: &MemoryScopeKey,
        memory_name: &str,
        max_bytes: usize,
    ) -> Result<Vec<EventLogEntry>> {
        validate_memory_name(memory_name)?;
        let mut stmt = self.connection().prepare(
            "SELECT seq, join_barrier_epoch, canonical_frame_key, local_seq, LENGTH(value), value
             FROM memory_store
             WHERE kind = 'event_log' AND scope_key = ?1 AND memory_name = ?2 AND run_key = ''
             ORDER BY seq ASC",
        )?;
        let mut rows = stmt.query(params![scope.as_str(), memory_name])?;
        let mut entries = Vec::new();
        let mut used_bytes: usize = 0;
        while let Some(row) = rows.next()? {
            let seq = u64::try_from(row.get::<_, i64>(0)?).map_err(|_| Error::Unrecognized)?;
            let payload_len =
                usize::try_from(row.get::<_, i64>(4)?).map_err(|_| Error::Unrecognized)?;
            // Exact JSON entry bytes: {"payload":<p>,"seq":<seq>} (+ leading comma)
            let entry_bytes = 19usize
                .checked_add(payload_len)
                .and_then(|n| n.checked_add(decimal_digits(seq)))
                .and_then(|n| n.checked_add(usize::from(!entries.is_empty())))
                .ok_or(Error::BudgetExceeded)?;
            used_bytes = used_bytes
                .checked_add(entry_bytes)
                .ok_or(Error::BudgetExceeded)?;
            if used_bytes > max_bytes {
                return Err(Error::BudgetExceeded);
            }
            let join_barrier_epoch =
                u64::try_from(row.get::<_, i64>(1)?).map_err(|_| Error::Unrecognized)?;
            let canonical_frame_key = FrameKey::new(row.get::<_, String>(2)?)?;
            let local_seq =
                u64::try_from(row.get::<_, i64>(3)?).map_err(|_| Error::Unrecognized)?;
            let payload: Vec<u8> = row.get(5)?;
            entries.push(EventLogEntry {
                seq,
                join_barrier_epoch,
                canonical_frame_key,
                local_seq,
                payload,
            });
        }
        Ok(entries)
    }

    /// Commits a join-barrier outbox of deferred `KeyValue` blind `put`s and
    /// `EventLog` appends in a single atomic transaction, ordering `EventLog`
    /// entries deterministically by `(join_barrier_epoch, canonical_frame_key, local_seq)`.
    pub fn commit_memory_barrier(
        &mut self,
        outbox: &BarrierOutbox,
    ) -> Result<Vec<EventLogAppendResult>> {
        self.commit_memory_barrier_inner(outbox, None)
    }

    /// Atomically commits a join-barrier outbox together with the enclosing barrier step's
    /// durable checkpoint in a single SQLite transaction, eliminating any crash window between
    /// barrier commit and checkpoint recording.
    pub fn commit_memory_barrier_with_checkpoint(
        &mut self,
        outbox: &BarrierOutbox,
        run_id: &str,
        frame_key: &FrameKey,
        checkpoint: &[u8],
    ) -> Result<Vec<EventLogAppendResult>> {
        self.commit_memory_barrier_inner(outbox, Some((run_id, frame_key, checkpoint)))
    }

    fn commit_memory_barrier_inner(
        &mut self,
        outbox: &BarrierOutbox,
        checkpoint: Option<(&str, &FrameKey, &[u8])>,
    ) -> Result<Vec<EventLogAppendResult>> {
        let mut kv_puts: Vec<&BarrierKvPut> = outbox.kv_puts.iter().collect();
        kv_puts.sort_by(|a, b| {
            (
                a.canonical_frame_key.as_str(),
                a.local_seq,
                a.scope.as_str(),
                a.memory_name.as_str(),
                a.key.as_slice(),
            )
                .cmp(&(
                    b.canonical_frame_key.as_str(),
                    b.local_seq,
                    b.scope.as_str(),
                    b.memory_name.as_str(),
                    b.key.as_slice(),
                ))
        });

        let mut event_appends: Vec<&BarrierEventAppend> = outbox.event_appends.iter().collect();
        event_appends.sort_by(|a, b| {
            (
                a.join_barrier_epoch,
                a.canonical_frame_key.as_str(),
                a.local_seq,
                a.scope.as_str(),
                a.memory_name.as_str(),
                a.idempotency_key.as_str(),
            )
                .cmp(&(
                    b.join_barrier_epoch,
                    b.canonical_frame_key.as_str(),
                    b.local_seq,
                    b.scope.as_str(),
                    b.memory_name.as_str(),
                    b.idempotency_key.as_str(),
                ))
        });

        let tx = self.writer()?;
        if let Some((run_id, _, _)) = checkpoint
            && !matches!(
                super::migration::run_fence_status_tx(&tx, run_id)?,
                super::RunFenceStatus::Unfenced
            )
        {
            return Err(Error::RunFenced);
        }
        for put in kv_puts {
            validate_memory_name(&put.memory_name)?;
            apply_kv_put_idempotent(
                &tx,
                &put.run_id,
                &put.scope,
                &put.memory_name,
                &put.idempotency_key,
                &put.key,
                &put.value,
            )?;
        }
        let mut results = Vec::with_capacity(event_appends.len());
        let entries = event_appends
            .into_iter()
            .map(|append| EventLogAppend {
                run_id: &append.run_id,
                scope: &append.scope,
                memory_name: &append.memory_name,
                idempotency_key: &append.idempotency_key,
                join_barrier_epoch: append.join_barrier_epoch,
                canonical_frame_key: &append.canonical_frame_key,
                local_seq: append.local_seq,
                payload: &append.payload,
            })
            .collect::<Vec<_>>();
        for entry in &entries {
            results.push(apply_event_append(&tx, entry)?);
        }
        let changed_checkpoint = if let Some((run_id, frame_key, bytes)) = checkpoint {
            let changed = tx.execute(
                "INSERT INTO checkpoints (run_id, frame_key, checkpoint) VALUES (?1, ?2, ?3)
                 ON CONFLICT (run_id, frame_key) DO UPDATE SET checkpoint = excluded.checkpoint
                 WHERE checkpoints.checkpoint <> excluded.checkpoint",
                params![run_id, frame_key.as_str(), bytes],
            )? != 0;
            changed.then_some((run_id, frame_key))
        } else {
            None
        };
        tx.commit()?;
        if let Some((run_id, frame)) = changed_checkpoint {
            self.observe(run_id, super::RunCommit::Checkpoint(frame));
        }
        entries
            .iter()
            .zip(results)
            .map(|(entry, result)| self.projected_event_result(entry, result))
            .collect()
    }

    fn projected_event_result(
        &self,
        entry: &EventLogAppend<'_>,
        mut result: EventLogAppendResult,
    ) -> Result<EventLogAppendResult> {
        if self.journal.is_some() {
            let (_, seq) = event_append_receipt(self.connection(), entry)?
                .ok_or(Error::Missing("projected AFL EventLog receipt"))?;
            result.seq = u64::try_from(seq).map_err(|_| Error::Unrecognized)?;
        }
        Ok(result)
    }
}

fn validate_memory_name(name: &str) -> Result<()> {
    if name.is_empty() {
        return Err(Error::Invalid("memory name"));
    }
    Ok(())
}

fn read_kv(
    conn: &Connection,
    scope: &MemoryScopeKey,
    memory_name: &str,
    key: &[u8],
) -> Result<Option<KvEntry>> {
    let row = conn
        .query_row(
            "SELECT value, version FROM memory_store
             WHERE kind = 'kv' AND scope_key = ?1 AND memory_name = ?2
               AND run_key = '' AND seq = 0 AND entry_key = ?3",
            params![scope.as_str(), memory_name, key],
            |row| Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, i64>(1)?)),
        )
        .optional()?;
    row.map(|(value, version)| {
        let version = u64::try_from(version).map_err(|_| Error::Unrecognized)?;
        Ok(KvEntry { value, version })
    })
    .transpose()
}

fn apply_kv_put_idempotent(
    tx: &Transaction<'_>,
    run_id: &str,
    scope: &MemoryScopeKey,
    memory_name: &str,
    idempotency_key: &str,
    key: &[u8],
    value: &[u8],
) -> Result<u64> {
    if run_id.is_empty() {
        return Err(Error::Invalid("memory kv_put run_id"));
    }
    if idempotency_key.is_empty() {
        return Err(Error::Invalid("memory kv_put idempotency key"));
    }
    let mut hasher = Sha256::new();
    hasher.update(b"afl/memory-put@1\0");
    hasher.update((key.len() as u64).to_be_bytes());
    hasher.update(key);
    hasher.update((value.len() as u64).to_be_bytes());
    hasher.update(value);
    let digest = format!("sha256:{}", hex_lower(&hasher.finalize()));

    if let Some((saved_digest, saved_version)) = tx
        .query_row(
            "SELECT meta, version FROM memory_store
             WHERE kind = 'idem_put' AND scope_key = ?1 AND memory_name = ?2
               AND run_key = ?3 AND seq = 0 AND entry_key = ?4",
            params![
                scope.as_str(),
                memory_name,
                run_id,
                idempotency_key.as_bytes()
            ],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
        )
        .optional()?
    {
        if saved_digest != digest {
            return Err(Error::Conflict("memory kv_put idempotency key"));
        }
        return u64::try_from(saved_version).map_err(|_| Error::Unrecognized);
    }

    let next = apply_kv_put(tx, scope, memory_name, key, value)?;
    let next_i64 = i64::try_from(next).map_err(|_| Error::Invalid("memory version overflow"))?;
    tx.execute(
        "INSERT INTO memory_store
         (kind, scope_key, memory_name, run_key, seq, entry_key, value, version, join_barrier_epoch, canonical_frame_key, local_seq, run_id, meta)
         VALUES ('idem_put', ?1, ?2, ?3, 0, ?4, ?5, ?6, 0, NULL, 0, ?3, ?7)",
        params![
            scope.as_str(),
            memory_name,
            run_id,
            idempotency_key.as_bytes(),
            key,
            next_i64,
            digest,
        ],
    )?;
    Ok(next)
}

fn apply_kv_put(
    tx: &Transaction<'_>,
    scope: &MemoryScopeKey,
    memory_name: &str,
    key: &[u8],
    value: &[u8],
) -> Result<u64> {
    let current = read_kv(tx, scope, memory_name, key)?.map_or(0, |entry| entry.version);
    let next = current
        .checked_add(1)
        .ok_or(Error::Invalid("memory version overflow"))?;
    let next_i64 = i64::try_from(next).map_err(|_| Error::Invalid("memory version overflow"))?;
    tx.execute(
        "INSERT INTO memory_store
         (kind, scope_key, memory_name, run_key, seq, entry_key, value, version, join_barrier_epoch, canonical_frame_key, local_seq, run_id, meta)
         VALUES ('kv', ?1, ?2, '', 0, ?3, ?4, ?5, 0, NULL, 0, NULL, '')
         ON CONFLICT (kind, scope_key, memory_name, run_key, seq, entry_key)
         DO UPDATE SET value = excluded.value, version = excluded.version",
        params![scope.as_str(), memory_name, key, value, next_i64],
    )?;
    Ok(next)
}

pub(super) fn event_append_receipt(
    conn: &Connection,
    entry: &EventLogAppend<'_>,
) -> Result<Option<(String, i64)>> {
    Ok(conn
        .query_row(
            "SELECT meta, version
             FROM memory_store
             WHERE kind = 'idem_log' AND scope_key = ?1 AND memory_name = ?2
               AND run_key = ?3 AND seq = 0 AND entry_key = ?4",
            params![
                entry.scope.as_str(),
                entry.memory_name,
                entry.run_id,
                entry.idempotency_key.as_bytes()
            ],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
        )
        .optional()?)
}

pub(super) fn apply_event_append(
    tx: &Transaction<'_>,
    entry: &EventLogAppend<'_>,
) -> Result<EventLogAppendResult> {
    validate_memory_name(entry.memory_name)?;
    if entry.run_id.is_empty() {
        return Err(Error::Invalid("memory event_log run_id"));
    }
    if entry.idempotency_key.is_empty() {
        return Err(Error::Invalid("memory event_log idempotency key"));
    }
    let epoch_i64 = i64::try_from(entry.join_barrier_epoch)
        .map_err(|_| Error::Invalid("join_barrier_epoch"))?;
    let local_seq_i64 = i64::try_from(entry.local_seq).map_err(|_| Error::Invalid("local_seq"))?;
    let digest = event_append_digest(
        entry.join_barrier_epoch,
        entry.canonical_frame_key,
        entry.local_seq,
        entry.payload,
    );

    if let Some((saved_digest, seq)) = event_append_receipt(tx, entry)? {
        if saved_digest != digest {
            return Err(Error::Conflict("memory event_log idempotency key"));
        }
        let seq = u64::try_from(seq).map_err(|_| Error::Unrecognized)?;
        return Ok(EventLogAppendResult {
            seq,
            replayed: true,
        });
    }

    let next_seq: i64 = tx.query_row(
        "SELECT coalesce(max(seq), 0) + 1
         FROM memory_store
         WHERE kind = 'event_log' AND scope_key = ?1 AND memory_name = ?2 AND run_key = ''",
        params![entry.scope.as_str(), entry.memory_name],
        |row| row.get(0),
    )?;
    tx.execute(
        "INSERT INTO memory_store
         (kind, scope_key, memory_name, run_key, seq, entry_key, value, version, join_barrier_epoch, canonical_frame_key, local_seq, run_id, meta)
         VALUES ('event_log', ?1, ?2, '', ?3, X'', ?4, 0, ?5, ?6, ?7, ?8, ?9)",
        params![
            entry.scope.as_str(),
            entry.memory_name,
            next_seq,
            entry.payload,
            epoch_i64,
            entry.canonical_frame_key.as_str(),
            local_seq_i64,
            entry.run_id,
            entry.idempotency_key
        ],
    )?;
    tx.execute(
        "INSERT INTO memory_store
         (kind, scope_key, memory_name, run_key, seq, entry_key, value, version, join_barrier_epoch, canonical_frame_key, local_seq, run_id, meta)
         VALUES ('idem_log', ?1, ?2, ?3, 0, ?4, X'', ?5, 0, NULL, 0, ?3, ?6)",
        params![
            entry.scope.as_str(),
            entry.memory_name,
            entry.run_id,
            entry.idempotency_key.as_bytes(),
            next_seq,
            digest
        ],
    )?;
    let seq = u64::try_from(next_seq).map_err(|_| Error::Unrecognized)?;
    Ok(EventLogAppendResult {
        seq,
        replayed: false,
    })
}

fn event_append_digest(
    join_barrier_epoch: u64,
    canonical_frame_key: &FrameKey,
    local_seq: u64,
    payload: &[u8],
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"afl/memory-event-append@1\0");
    hasher.update(join_barrier_epoch.to_be_bytes());
    hasher.update((canonical_frame_key.as_str().len() as u64).to_be_bytes());
    hasher.update(canonical_frame_key.as_str().as_bytes());
    hasher.update(local_seq.to_be_bytes());
    hasher.update((payload.len() as u64).to_be_bytes());
    hasher.update(payload);
    format!("sha256:{}", hex_lower(&hasher.finalize()))
}

fn decode_event(row: &rusqlite::Row<'_>) -> rusqlite::Result<Result<EventLogEntry>> {
    let seq: i64 = row.get(0)?;
    let join_barrier_epoch: i64 = row.get(1)?;
    let canonical_frame_key: String = row.get(2)?;
    let local_seq: i64 = row.get(3)?;
    let payload: Vec<u8> = row.get(4)?;
    Ok((|| {
        Ok(EventLogEntry {
            seq: u64::try_from(seq).map_err(|_| Error::Unrecognized)?,
            join_barrier_epoch: u64::try_from(join_barrier_epoch)
                .map_err(|_| Error::Unrecognized)?,
            canonical_frame_key: FrameKey::new(canonical_frame_key)?,
            local_seq: u64::try_from(local_seq).map_err(|_| Error::Unrecognized)?,
            payload,
        })
    })())
}

fn cas_request_digest(key: &[u8], expected_version: u64, value: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"afl/memory-cas-put@1\0");
    hasher.update((key.len() as u64).to_be_bytes());
    hasher.update(key);
    hasher.update(expected_version.to_be_bytes());
    hasher.update((value.len() as u64).to_be_bytes());
    hasher.update(value);
    format!("sha256:{}", hex_lower(&hasher.finalize()))
}

fn decimal_digits(mut n: u64) -> usize {
    let mut digits = 1;
    while n >= 10 {
        n /= 10;
        digits += 1;
    }
    digits
}

fn hex_lower(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(&mut out, "{byte:02x}").expect("writing to String cannot fail");
    }
    out
}
