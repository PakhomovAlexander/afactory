//! Freeze an input window and persist deterministic analysis revisions.

use std::collections::{BTreeMap, BTreeSet};

use af_contracts::{backlog::is_report_id, is_digest};

use super::contracts::{Analysis, Batch, Field, Frozen, Item, ItemSchema, Revision};
use super::{Collection, value_id};

const POLICY: &str = "af/report-match-exact-observed@1";

impl Collection<'_> {
    pub(super) fn validate_batches(&self) -> Result<(), String> {
        for (id, batch) in &self.state.batches {
            let frozen = &batch.frozen;
            if !is_report_id(id)
                || frozen.batch_id != *id
                || frozen.policy != POLICY
                || !is_digest(&frozen.grant_id)
                || !(1..=super::MAX_BUDGET).contains(&frozen.analysis_budget)
                || frozen.cutoff > self.state.imports.len() as u64
                || frozen.members.len() > frozen.analysis_budget
                || frozen.members.windows(2).any(|pair| pair[0] >= pair[1])
                || frozen
                    .members
                    .iter()
                    .any(|member| *member == 0 || *member > frozen.cutoff)
            {
                return Err("invalid frozen Report collection batch".into());
            }
            for (revision, plan) in &batch.revisions {
                let mut seen = BTreeSet::new();
                if !is_report_id(revision)
                    || plan
                        .split
                        .iter()
                        .any(|seq| frozen.members.binary_search(seq).is_err())
                    || plan.groups.iter().flatten().any(|group| {
                        group.is_empty()
                            || group.iter().any(|seq| {
                                frozen.members.binary_search(seq).is_err()
                                    || !seen.insert(*seq)
                                    || (group.len() > 1 && plan.split.contains(seq))
                            })
                    })
                {
                    return Err("invalid Report collection analysis revision".into());
                }
            }
        }
        Ok(())
    }

    pub fn freeze(&mut self, id: &str) -> Result<(), String> {
        if !is_report_id(id) {
            return Err("invalid Report collection batch ID".into());
        }
        if self.state.batches.contains_key(id) {
            return Ok(());
        }
        let start = self
            .state
            .batches
            .values()
            .map(|batch| batch.frozen.cutoff)
            .max()
            .unwrap_or(0);
        let mut cutoff = start;
        let budget = self.grant.grant.analysis_budget;
        let mut members = Vec::new();
        // Select one authorized projection per source for new batches. Existing
        // batches keep the exact sequence they originally froze.
        let current = self.current_sequences();
        for seq in start + 1..=self.state.imports.len() as u64 {
            cutoff = seq;
            if current.contains(&seq) {
                members.push(seq);
                if members.len() == budget {
                    break;
                }
            }
        }
        self.state.batches.insert(
            id.into(),
            Batch {
                frozen: Frozen {
                    batch_id: id.into(),
                    cutoff,
                    grant_id: self.grant.id.clone(),
                    analysis_budget: budget,
                    members,
                    policy: POLICY.into(),
                },
                revisions: BTreeMap::new(),
            },
        );
        self.persist()
    }

    pub fn prepare_analysis(
        &mut self,
        batch_id: &str,
        revision: &str,
        split: BTreeSet<u64>,
    ) -> Result<(), String> {
        if !is_report_id(revision) {
            return Err("invalid Report analysis revision ID".into());
        }
        let batch = self
            .state
            .batches
            .get_mut(batch_id)
            .ok_or("unknown frozen Report batch")?;
        if let Some(plan) = batch.revisions.get(revision) {
            if plan.split != split {
                return Err("Report analysis revision already names a different split".into());
            }
            return Ok(());
        }
        if split
            .iter()
            .any(|seq| batch.frozen.members.binary_search(seq).is_err())
        {
            return Err("disputed match must name a member of the frozen batch".into());
        }
        batch.revisions.insert(
            revision.into(),
            Revision {
                split,
                groups: None,
            },
        );
        self.persist()
    }

    pub fn analyze(
        &mut self,
        batch_id: &str,
        revision: &str,
        split: BTreeSet<u64>,
    ) -> Result<(), String> {
        self.prepare_analysis(batch_id, revision, split.clone())?;
        let batch = &self.state.batches[batch_id];
        if batch.revisions[revision].groups.is_some() {
            return Ok(());
        }

        let mut by_fact = BTreeMap::<String, Vec<u64>>::new();
        let mut groups = Vec::new();
        for seq in &batch.frozen.members {
            let Some(row) = self.observation(*seq) else {
                continue;
            };
            if let Some(fact) = row
                .fields
                .get(&Field::Observed)
                .and_then(serde_json::Value::as_str)
                .filter(|_| !split.contains(seq))
            {
                by_fact.entry(fact.into()).or_default().push(*seq);
            } else {
                groups.push(vec![*seq]);
            }
        }
        groups.extend(by_fact.into_values());
        groups.sort_unstable();
        self.state
            .batches
            .get_mut(batch_id)
            .expect("validated batch")
            .revisions
            .get_mut(revision)
            .expect("prepared analysis")
            .groups = Some(groups);
        self.persist()
    }

    pub(super) fn batch_views(&self) -> Result<(Vec<Frozen>, Vec<Analysis>), String> {
        let mut batches = Vec::new();
        let mut analyses = Vec::new();
        for batch in self.state.batches.values() {
            let mut frozen = batch.frozen.clone();
            frozen
                .members
                .retain(|seq| self.observation(*seq).is_some());
            for (revision, plan) in &batch.revisions {
                let Some(groups) = &plan.groups else { continue };
                let mut items = Vec::new();
                for group in groups {
                    // A group that combined a withdrawn or expired source is suppressed.
                    // An explicit new analysis revision can regroup the remaining sources.
                    let Some(sources) = group
                        .iter()
                        .map(|seq| self.observation(*seq))
                        .collect::<Option<Vec<_>>>()
                    else {
                        continue;
                    };
                    let item_id = value_id(&(
                        ItemSchema::V1,
                        &self.state.destination_id,
                        &frozen.batch_id,
                        group[0],
                    ))?;
                    let revision_id = value_id(&(&item_id, revision, group, &frozen.policy))?;
                    items.push(Item {
                        schema: ItemSchema::V1,
                        item_id,
                        revision_id,
                        batch_id: frozen.batch_id.clone(),
                        analysis_policy: frozen.policy.clone(),
                        analysis_revision: revision.clone(),
                        members: group.clone(),
                        sources,
                    });
                }
                analyses.push(Analysis {
                    batch_id: frozen.batch_id.clone(),
                    revision: revision.clone(),
                    disputed: plan
                        .split
                        .iter()
                        .filter(|seq| frozen.members.contains(seq))
                        .copied()
                        .collect(),
                    items,
                    paid_inference_calls: 0,
                });
            }
            batches.push(frozen);
        }
        Ok((batches, analyses))
    }
}
