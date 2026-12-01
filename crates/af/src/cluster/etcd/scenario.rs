use super::super::direct_task::{Confirmation, Status};
use super::super::scenario::{Attachment, Binding, Record};
use super::*;

const MAX_SCENARIO_BYTES: usize = 192 * 1024;
// Preserve room for a JSON-escaped reason and a fence receipt. Reasons on this
// surface are bounded before the terminal transition.
const CANCELLATION_HEADROOM: usize = 8 * 1024;

impl Client<'_> {
    fn scenario_key(&self, id: &str) -> Result<String> {
        af_scenario::contract::name(id).map_err(|_| Failure::InvalidInput)?;
        Ok(self.profile.key(&format!("scenario-runs/{id}")))
    }

    fn scenario_record(&self, row: &Kv, id: &str) -> Result<Record> {
        if row.lease.as_deref().is_some_and(|lease| lease != "0")
            || row.value.len() > MAX_SCENARIO_BYTES.div_ceil(3) * 4
        {
            return Err(Failure::InvalidResponse);
        }
        let record: Record = row.decode()?;
        if record.run.id != id {
            return Err(Failure::IdentityMismatch);
        }
        record.validate().map_err(|_| Failure::InvalidResponse)?;
        Ok(record)
    }

    fn scenario_write(
        &self,
        key: &str,
        record: &Record,
        identity: Option<&Kv>,
        current: Option<&Kv>,
    ) -> Result<u64> {
        record.validate().map_err(|_| Failure::InvalidInput)?;
        let maximum = if record.active() {
            MAX_SCENARIO_BYTES - CANCELLATION_HEADROOM
        } else {
            MAX_SCENARIO_BYTES
        };
        if serde_json::to_vec(record)
            .map_err(|_| Failure::InvalidInput)?
            .len()
            > maximum
        {
            return Err(Failure::BoundsExceeded);
        }
        self.write(
            vec![
                compare(&self.profile.key("identity"), identity),
                compare(key, current),
            ],
            vec![put(key, record)],
        )?
        .ok_or(Failure::Conflict)?
        .revision()
    }

    fn scenario_rows(&self, key: &str) -> Result<Vec<Range>> {
        let (_, rows) = self.read(vec![
            range(&self.profile.key("identity")),
            range(&self.profile.key("capacity")),
            range(key),
            self.mac_epoch_range(),
        ])?;
        self.authority(&rows)?;
        Ok(rows)
    }

    pub(in crate::cluster) fn admit_scenario(&self, requested: &Record) -> Result<Record> {
        let id = &requested.run.id;
        let key = self.scenario_key(id)?;
        let rows = self.scenario_rows(&key)?;
        if let Some(row) = one(&rows[2], &key)? {
            let existing = self.scenario_record(row, id)?;
            if existing.namespace_id != requested.namespace_id
                || existing.run.pin.revision != requested.run.pin.revision
                || existing.run.frames["root"].inputs != requested.run.frames["root"].inputs
            {
                return Err(Failure::RetryMismatch);
            }
            return Ok(existing);
        }
        self.scenario_write(
            &key,
            requested,
            one(&rows[0], &self.profile.key("identity"))?,
            None,
        )?;
        Ok(requested.clone())
    }

    pub(in crate::cluster) fn scenario(&self, context: &str, id: &str) -> Result<(Record, u64)> {
        let key = self.scenario_key(id)?;
        let rows = self.scenario_rows(&key)?;
        let row = one(&rows[2], &key)?.ok_or(Failure::MissingDispatch)?;
        let record = self.scenario_record(row, id)?;
        if record.namespace_id != self.profile.namespace_id(context) {
            return Err(Failure::IdentityMismatch);
        }
        Ok((
            record,
            row.mod_revision
                .parse()
                .map_err(|_| Failure::InvalidResponse)?,
        ))
    }

    pub(in crate::cluster) fn save_scenario(&self, record: &Record, revision: u64) -> Result<u64> {
        let key = self.scenario_key(&record.run.id)?;
        let rows = self.scenario_rows(&key)?;
        let row = one(&rows[2], &key)?.ok_or(Failure::MissingDispatch)?;
        if row.mod_revision != revision.to_string() {
            return Err(Failure::Conflict);
        }
        self.scenario_write(
            &key,
            record,
            one(&rows[0], &self.profile.key("identity"))?,
            Some(row),
        )
    }

    fn check_parent(&self, binding: &Binding, epoch: Option<u64>) -> Result<(Record, Value)> {
        let key = self.scenario_key(&binding.run_id)?;
        let (_, rows) = self.read(vec![range(&key)])?;
        let row = one(&rows[0], &key)?.ok_or(Failure::InvalidResponse)?;
        let parent = self.scenario_record(row, &binding.run_id)?;
        if !parent.run.status.active()
            || parent.pending.as_ref() != Some(binding)
            || af_scenario::runtime::now().map_err(|_| Failure::InvalidResponse)?
                >= binding.deadline_unix_ms
        {
            return Err(Failure::ScenarioFenced);
        }
        if epoch.is_some_and(|epoch| epoch != parent.controller_epoch) {
            return Err(Failure::StaleEpoch);
        }
        Ok((parent, compare(&key, Some(row))))
    }

    pub(in crate::cluster) fn scenario_child(&self, parent: &Attachment) -> Result<Option<Status>> {
        self.check_parent(&parent.binding, Some(parent.epoch))?;
        let status = self.confirmed_task(&parent.binding.task_id)?;
        if status
            .as_ref()
            .is_some_and(|status| !status.record.bound_to(&parent.binding))
        {
            return Err(Failure::RetryMismatch);
        }
        Ok(status)
    }

    pub(in crate::cluster) fn scenario_confirmation(
        &self,
        record: &Confirmation,
        parent: &Attachment,
    ) -> Result<Value> {
        let binding = &parent.binding;
        let (run, check) = self.check_parent(binding, Some(parent.epoch))?;
        let target = run.target(binding).map_err(|_| Failure::InvalidResponse)?;
        if !record.bound_to(binding)
            || record.limits.tokens > target.max_tokens
            || run.namespace_id != self.profile.namespace_id(&record.placement.context)
        {
            return Err(Failure::InvalidInput);
        }
        Ok(check)
    }

    pub(in crate::cluster) fn check_scenario_child(&self, binding: &Binding) -> Result<()> {
        for _ in 0..4 {
            let (_, check) = self.check_parent(binding, None)?;
            if self
                .write(vec![check], vec![range(&self.profile.key("identity"))])?
                .is_some()
            {
                return Ok(());
            }
        }
        Err(Failure::Conflict)
    }

    /// These comparisons must accompany the effect in its etcd transaction. Checking
    /// only the current parent status before a write would let a stale worker win.
    pub(in crate::cluster) fn scenario_child_fence(
        &self,
        record: &Confirmation,
    ) -> Result<Vec<Value>> {
        record
            .parent
            .iter()
            .map(|binding| self.check_parent(binding, None).map(|(_, check)| check))
            .collect()
    }
}
