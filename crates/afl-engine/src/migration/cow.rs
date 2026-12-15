//! Paid-Key Copy-on-Write (COW) Index.
//!
//! Migrated runs inherit all committed paid/idempotent effect keys from their
//! ancestor runs read-only via `paid_key_cow_lineage` without copying historical
//! payloads. New paid mutations in the target run write strictly into the target
//! run's own `paid_key_cow_overlay`, and any attempt to re-charge an already-paid
//! idempotency key fails closed.

use crate::storage::{
    CowLineageEntry, PaidKeyEntry, PaidKeyOverlayRecord, PaidKeyWrite, Result, Store,
};

/// Facade over the durable SQLite paid-key COW index.
pub struct PaidKeyCowIndex<'a> {
    store: &'a mut Store,
}

impl<'a> PaidKeyCowIndex<'a> {
    pub fn new(store: &'a mut Store) -> Self {
        Self { store }
    }

    /// Looks up `(authority_instance_id, idempotency_key)` starting at `run_id` and
    /// walking read-only ancestor lineage without copying historical payloads.
    pub fn lookup(
        &self,
        run_id: &str,
        authority_instance_id: &str,
        idempotency_key: &str,
    ) -> Result<Option<PaidKeyEntry>> {
        self.store
            .lookup_paid_key(run_id, authority_instance_id, idempotency_key)
    }

    /// Returns `true` if `(authority_instance_id, idempotency_key)` is already paid
    /// in `run_id` or any read-only ancestor.
    pub fn is_paid(
        &self,
        run_id: &str,
        authority_instance_id: &str,
        idempotency_key: &str,
    ) -> Result<bool> {
        Ok(self
            .lookup(run_id, authority_instance_id, idempotency_key)?
            .is_some())
    }

    /// Writes a new paid key into `run_id`'s local COW overlay.
    /// Never mutates ancestor runs and fails closed with `storage::Error::PaidKeyDoubleSpend`
    /// if the key was already paid with different metadata.
    pub fn record_overlay(
        &mut self,
        run_id: &str,
        record: &PaidKeyOverlayRecord,
    ) -> Result<PaidKeyWrite> {
        self.store.record_paid_key_overlay(run_id, record)
    }

    /// Returns the ancestor lineage chain for `run_id` (nearest parent first).
    pub fn lineage(&self, run_id: &str) -> Result<Vec<CowLineageEntry>> {
        self.store.paid_key_lineage(run_id)
    }

    /// Lists all effective paid keys visible to `run_id` (both local overlay and
    /// read-only inherited ancestor keys).
    pub fn list_effective(&self, run_id: &str) -> Result<Vec<PaidKeyEntry>> {
        self.store.list_effective_paid_keys(run_id)
    }
}
