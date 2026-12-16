//! Inputs and outcomes for producing fenced cluster batch receipts.

use std::collections::BTreeSet;

use sha2::{Digest as _, Sha256};

use super::{
    BatchReceipt, ClusterCoordinator, Error, EtcdBackend, ForBatchConfig, MAX_BATCH_SIZE,
    MAX_BUFFER_BATCHES, MAX_ROARING32_SHARDS, OwnerFence, Result, SubReceipt, merkle,
    sub_receipt_wire,
};

/// Result of one shard in manifest order. An error code indexes the producer's
/// declared code vocabulary, including for a quarantined shard.
#[derive(Debug, Clone)]
pub struct ShardOutcome {
    pub row_count: u64,
    pub receipt_digest: String,
    pub is_dlq: bool,
    pub error_code: Option<usize>,
}

/// Producer for an ordered shard inventory. The same inventory and vocabulary
/// define both the admission bounds and the receipts produced after dispatch.
pub struct ForBatchProducer {
    config: ForBatchConfig,
    shard_ids: Vec<String>,
    error_codes: Vec<String>,
    contract_digest: String,
    fits_receipt_allowance: bool,
}

/// Work input and receipt producer made available by successful window admission.
pub struct AdmittedForBatch<'a> {
    producer: &'a ForBatchProducer,
    run_id: String,
    slot_id: String,
    owner: OwnerFence,
}

/// An ordinary aggregate with producer-owned inventory evidence. Decoding a
/// stored receipt does not confer the authority to submit it as a new aggregate.
#[derive(Debug, Clone)]
pub struct AggregateBatchReceipt(BatchReceipt);

impl AggregateBatchReceipt {
    pub fn as_receipt(&self) -> &BatchReceipt {
        &self.0
    }
}

impl ForBatchProducer {
    pub fn new(
        for_batch_id: String,
        buffer_batches: u16,
        batch_size: u32,
        initial_frontier_digest: String,
        shard_ids: Vec<String>,
        error_codes: Vec<String>,
    ) -> Result<Self> {
        Self::from_config(
            ForBatchConfig {
                for_batch_id,
                buffer_batches,
                batch_size,
                total_shards: shard_ids.len() as u64,
                initial_frontier_digest,
            },
            shard_ids,
            error_codes,
        )
    }

    /// Validate a declared window against its complete receipt inventory.
    pub fn from_config(
        config: ForBatchConfig,
        shard_ids: Vec<String>,
        error_codes: Vec<String>,
    ) -> Result<Self> {
        if !(1..=MAX_BUFFER_BATCHES).contains(&config.buffer_batches) {
            return Err(Error::Invalid("buffer_batches (must be 1..=1024)"));
        }
        if !(1..=MAX_BATCH_SIZE).contains(&config.batch_size) {
            return Err(Error::Invalid("batch_size (must be 1..=256)"));
        }
        if config.total_shards > MAX_ROARING32_SHARDS {
            return Err(Error::Invalid(
                "total_shards exceeds Roaring32 representable limit (u32::MAX + 1)",
            ));
        }
        if config.total_shards != shard_ids.len() as u64 {
            return Err(Error::Invalid(
                "ordered shard inventory must match total_shards",
            ));
        }

        let mut vocabulary = BTreeSet::new();
        let mut longest_code = 0;
        for code in &error_codes {
            merkle::validate_identifier(code, "for_batch error code")?;
            if !vocabulary.insert(code.as_str()) {
                return Err(Error::Invalid("duplicate for_batch error code"));
            }
            longest_code = longest_code.max(code.len());
        }
        let mut fits_receipt_allowance = true;
        for batch in shard_ids.chunks(config.batch_size as usize) {
            let mut seen = BTreeSet::new();
            let budget = sub_receipt_wire::identifier_budget(batch.len());
            for id in batch {
                merkle::validate_identifier(id, "for_batch shard ID")?;
                if !seen.insert(id) {
                    return Err(Error::Invalid("duplicate for_batch shard ID within batch"));
                }
                fits_receipt_allowance &= id.len().saturating_add(longest_code) <= budget;
            }
        }

        // Length-prefix each string and count both lists to preserve the boundaries.
        // The domain pins the receipt encoding and size rule used by this admission.
        // Code order matters because shard outcomes refer to codes by index.
        let mut hasher = Sha256::new();
        hasher.update(b"afl/for-batch-receipt-contract@1");
        hasher.update(super::coordinator::BATCH_ITEM_SCHEMA.as_bytes());
        hasher.update((super::MAX_SUB_RECEIPTS_BYTES as u64).to_be_bytes());
        hasher.update(config.buffer_batches.to_be_bytes());
        hasher.update(config.batch_size.to_be_bytes());
        hasher.update(config.total_shards.to_be_bytes());
        hasher.update((vocabulary.len() as u64).to_be_bytes());
        for value in [
            config.for_batch_id.as_str(),
            &config.initial_frontier_digest,
        ]
        .into_iter()
        .chain(shard_ids.iter().map(String::as_str))
        .chain(error_codes.iter().map(String::as_str))
        {
            hasher.update((value.len() as u64).to_be_bytes());
            hasher.update(value.as_bytes());
        }
        let contract_digest = format!(
            "sha256:{}",
            super::coordinator::hex_lower(&hasher.finalize())
        );
        Ok(Self {
            config,
            shard_ids,
            error_codes,
            contract_digest,
            fits_receipt_allowance,
        })
    }

    pub(super) fn config(&self) -> &ForBatchConfig {
        &self.config
    }

    pub(super) fn contract_digest(&self) -> &str {
        &self.contract_digest
    }

    pub(super) fn validate_receipt_allowance(&self) -> Result<()> {
        if !self.fits_receipt_allowance {
            return Err(Error::Invalid(
                "for_batch shard IDs and permitted error codes exceed sub_receipt identifier allowance",
            ));
        }
        Ok(())
    }

    pub(super) fn validate_receipt(
        &self,
        receipt: &BatchReceipt,
        producer_created_aggregate: bool,
    ) -> Result<()> {
        if receipt.sub_receipts.is_empty()
            && (!producer_created_aggregate
                || receipt.aggregate_contract_digest.as_deref() != Some(self.contract_digest()))
        {
            return Err(Error::Invalid(
                "aggregate receipt lacks matching producer evidence",
            ));
        }
        for sub in &receipt.sub_receipts {
            if usize::try_from(sub.shard_idx)
                .ok()
                .and_then(|idx| self.shard_ids.get(idx))
                != Some(&sub.shard_id)
            {
                return Err(Error::Invalid(
                    "receipt shard ID does not match admitted inventory",
                ));
            }
            if sub
                .error_code
                .as_ref()
                .is_some_and(|code| !self.error_codes.contains(code))
            {
                return Err(Error::Invalid("undeclared for_batch error code"));
            }
        }
        Ok(())
    }

    fn shard_range(&self, batch_idx: u64) -> Result<(u64, u64)> {
        let width = u64::from(self.config.batch_size);
        let total_shards = self.config.total_shards;
        let expected_total_batches = total_shards.div_ceil(width);
        if batch_idx >= expected_total_batches {
            return Err(Error::BatchOutOfRange {
                batch_idx,
                expected_total_batches,
            });
        }
        let start = batch_idx * width;
        Ok((start, start.saturating_add(width).min(total_shards)))
    }

    /// Initialize the window before exposing work inputs.
    pub fn admit<B: EtcdBackend>(
        &self,
        coordinator: &mut ClusterCoordinator<B>,
        run_id: &str,
        slot_id: &str,
        fence: &OwnerFence,
    ) -> Result<(AdmittedForBatch<'_>, OwnerFence)> {
        let fence = coordinator.init_for_batch(run_id, slot_id, fence, self, None)?;
        Ok((self.handle(run_id, slot_id, &fence), fence))
    }

    /// Reopen work on an existing window under the current owner fence.
    pub fn resume<B: EtcdBackend>(
        &self,
        coordinator: &ClusterCoordinator<B>,
        run_id: &str,
        slot_id: &str,
        fence: &OwnerFence,
    ) -> Result<AdmittedForBatch<'_>> {
        coordinator.check_batch_producer(run_id, slot_id, fence, self)?;
        Ok(self.handle(run_id, slot_id, fence))
    }

    fn handle(&self, run_id: &str, slot_id: &str, fence: &OwnerFence) -> AdmittedForBatch<'_> {
        AdmittedForBatch {
            producer: self,
            run_id: run_id.into(),
            slot_id: slot_id.into(),
            owner: fence.clone(),
        }
    }
}

impl AdmittedForBatch<'_> {
    /// Reserve a durable receipt credit before exposing work. Retrying the
    /// same logical dispatch shares its credit, including after owner takeover.
    pub fn shards<B: EtcdBackend>(
        &self,
        coordinator: &mut ClusterCoordinator<B>,
        fence: &OwnerFence,
        batch_idx: u64,
    ) -> Result<&[String]> {
        self.check_owner(fence)?;
        let (start, end) = self.producer.shard_range(batch_idx)?;
        coordinator.update_dispatch_reservation(
            &self.run_id,
            &self.slot_id,
            fence,
            self.producer,
            batch_idx,
            true,
        )?;
        Ok(&self.producer.shard_ids[start as usize..end as usize])
    }

    /// Release a credit after the dispatcher has stopped the work and ruled
    /// out a pending outcome. Use the returned fence for further writes.
    pub fn cancel_dispatch<B: EtcdBackend>(
        &self,
        coordinator: &mut ClusterCoordinator<B>,
        fence: &OwnerFence,
        batch_idx: u64,
    ) -> Result<OwnerFence> {
        self.check_owner(fence)?;
        self.producer.shard_range(batch_idx)?;
        coordinator.update_dispatch_reservation(
            &self.run_id,
            &self.slot_id,
            fence,
            self.producer,
            batch_idx,
            false,
        )
    }

    fn check_owner(&self, fence: &OwnerFence) -> Result<()> {
        if self.owner.owner_id != fence.owner_id || self.owner.owner_epoch != fence.owner_epoch {
            return Err(Error::Invalid(
                "for_batch producer is bound to a different owner epoch",
            ));
        }
        Ok(())
    }

    /// Fold a complete set of healthy outcomes into an ordinary aggregate
    /// bound to the producer that admitted the ordered work.
    pub fn aggregate_receipt(
        &self,
        batch_idx: u64,
        fence: &OwnerFence,
        receipt_digest: String,
        outcomes: Vec<ShardOutcome>,
    ) -> Result<AggregateBatchReceipt> {
        let mut receipt = self.receipt(batch_idx, fence, receipt_digest, outcomes)?;
        if receipt.is_dlq
            || receipt
                .sub_receipts
                .iter()
                .any(|sub| sub.error_code.is_some())
        {
            return Err(Error::Invalid(
                "aggregate receipt requires healthy shard outcomes",
            ));
        }
        receipt.validate()?;
        receipt.sub_receipts.clear();
        receipt.aggregate_contract_digest = Some(self.producer.contract_digest.clone());
        Ok(AggregateBatchReceipt(receipt))
    }

    pub fn receipt(
        &self,
        batch_idx: u64,
        fence: &OwnerFence,
        receipt_digest: String,
        outcomes: Vec<ShardOutcome>,
    ) -> Result<BatchReceipt> {
        self.check_owner(fence)?;
        let (start, end) = self.producer.shard_range(batch_idx)?;
        if outcomes.len() as u64 != end - start {
            return Err(Error::Invalid("outcomes must cover the entire batch"));
        }
        let mut rows = 0u64;
        let mut is_dlq = false;
        let mut sub_receipts = Vec::with_capacity(outcomes.len());
        for (offset, outcome) in outcomes.into_iter().enumerate() {
            let error_code = outcome
                .error_code
                .map(|index| {
                    self.producer
                        .error_codes
                        .get(index)
                        .cloned()
                        .ok_or(Error::Invalid("undeclared for_batch error code"))
                })
                .transpose()?;
            if outcome.is_dlq && error_code.is_none() {
                return Err(Error::Invalid("DLQ outcome requires a declared error code"));
            }
            rows = rows
                .checked_add(outcome.row_count)
                .ok_or(Error::Invalid("sub_receipts row_count sum overflow"))?;
            is_dlq |= outcome.is_dlq;
            let shard_idx = start + offset as u64;
            sub_receipts.push(SubReceipt {
                shard_idx,
                shard_id: self.producer.shard_ids[shard_idx as usize].clone(),
                row_count: outcome.row_count,
                receipt_digest: outcome.receipt_digest,
                is_dlq: outcome.is_dlq,
                error_code,
            });
        }
        Ok(BatchReceipt::new(
            batch_idx,
            start,
            end,
            rows,
            fence,
            receipt_digest,
            is_dlq,
            sub_receipts,
        ))
    }
}
