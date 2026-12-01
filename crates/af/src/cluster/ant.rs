//! Cluster admission for the exact native Report Collection Scenario.

mod clock;

use std::{path::Path, sync::atomic::AtomicBool};

use af_project::{ProjectStore, backlog::collection::Collection};
use af_scenario::{
    contract::{Kind, Result, hash, name, require},
    report_collection,
    schedule::{AntMode, AntPin},
    state::{Run, Status},
};
use serde::{Deserialize, Serialize};

use super::{Failure, etcd::Client, profile::Profile, transitions::Identity};
use crate::scenario::host::AfHost;
pub(super) use clock::Proof;

const SCHEMA: &str = "af/cluster-ant-registration@2";
const OCCURRENCE: &str = "af/cluster-ant-occurrence@1";
const MAX_ANALYSIS_BUDGET: usize = 4096;
const RECENT: usize = 8;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Overlap {
    Forbid,
    #[default]
    Skip,
    Queue,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Outcome {
    Reserved,
    Succeeded,
    Failed,
    Cancelled,
    SkippedMissingTime,
    SkippedPaused,
    SkippedDisabled,
    SkippedMissed,
    SkippedBusy,
    RejectedOverlap,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Reservation {
    pub run_id: String,
    pub reserved_tokens: u64,
    pub analysis_budget: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Occurrence {
    schema: String,
    pub id: String,
    pub schedule_generation: u64,
    pub scheduled_unix_ms: u64,
    proof: Proof,
    pub outcome: Outcome,
    pub reservation: Option<Reservation>,
}

impl Occurrence {
    pub(super) fn valid(&self, incarnation: &str, generation: u64) -> bool {
        self.schema == OCCURRENCE
            && (1..=generation).contains(&self.schedule_generation)
            && self.proof.valid()
            && self.scheduled_unix_ms <= self.proof.earliest_unix_ms
            && occurrence_id(
                incarnation,
                self.schedule_generation,
                self.scheduled_unix_ms,
            )
            .is_ok_and(|id| id == self.id)
            && match (&self.reservation, self.outcome) {
                (
                    Some(r),
                    Outcome::Reserved | Outcome::Succeeded | Outcome::Failed | Outcome::Cancelled,
                ) => {
                    r.run_id == run_id(&self.id)
                        && r.reserved_tokens == 0
                        && (1..=MAX_ANALYSIS_BUDGET).contains(&r.analysis_budget)
                }
                (
                    None,
                    Outcome::Reserved | Outcome::Succeeded | Outcome::Failed | Outcome::Cancelled,
                )
                | (Some(_), _) => false,
                (None, _) => true,
            }
    }
}

fn occurrence_id(incarnation: &str, generation: u64, scheduled: u64) -> Result<String> {
    hash(&(OCCURRENCE, incarnation, generation, scheduled))
}

fn run_id(id: &str) -> String {
    format!("ant-{}", id.trim_start_matches("sha256:"))
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Registration {
    schema: String,
    profile_pin: String,
    pub(super) pin: AntPin,
    analysis_budget: usize,
    pub(super) ant_incarnation: String,
    pub(super) schedule_generation: u64,
    pub(super) confirmation: String,
    replaces: Option<String>,
    pub(super) overlap: Overlap,
    pub(super) mode: AntMode,
    pub(super) cursor: i64,
    pub(super) cutover: Option<Proof>,
    pub(super) previous_cursor: Option<i64>,
    enabled_after: Option<Proof>,
    last_clock: Option<Proof>,
    pub(super) active: Option<Occurrence>,
    pub(super) recent: Vec<Occurrence>,
}

impl Registration {
    fn new(
        profile_pin: String,
        pin: AntPin,
        analysis_budget: usize,
        overlap: Overlap,
    ) -> Result<Self> {
        let ant_incarnation = hash(&(SCHEMA, &profile_pin, &pin.definition.id))?;
        let cursor = pin.definition.schedule.initial_index(&pin.zone)?;
        let mut record = Self {
            schema: SCHEMA.into(),
            profile_pin,
            pin,
            analysis_budget,
            ant_incarnation,
            schedule_generation: 1,
            confirmation: String::new(),
            replaces: None,
            overlap,
            mode: AntMode::Disabled,
            cursor,
            cutover: None,
            previous_cursor: None,
            enabled_after: None,
            last_clock: None,
            active: None,
            recent: Vec::new(),
        };
        record.confirmation = record.confirmation()?;
        Ok(record)
    }

    fn confirmation(&self) -> Result<String> {
        hash(&(
            SCHEMA,
            &self.ant_incarnation,
            self.schedule_generation,
            &self.replaces,
            &self.pin.revision,
            self.analysis_budget,
            self.overlap,
        ))
    }

    fn profile_pin(profile: &Profile) -> Result<String> {
        hash(&(
            &profile.namespace,
            &profile.recovery_ref,
            Identity::new(profile, None),
        ))
    }

    pub(super) fn validate(&self, profile: &Profile, ant_id: &str) -> bool {
        self.schema == SCHEMA
            && Self::profile_pin(profile).is_ok_and(|id| id == self.profile_pin)
            && self.pin.definition.id == ant_id
            && (1..=MAX_ANALYSIS_BUDGET).contains(&self.analysis_budget)
            && self.pin.validate(&AfHost).is_ok()
            && self.exact_scenario()
            && hash(&(SCHEMA, &self.profile_pin, ant_id)).is_ok_and(|id| id == self.ant_incarnation)
            && self.confirmation().is_ok_and(|id| id == self.confirmation)
            && self.schedule_generation > 0
            && (self.schedule_generation == 1) == self.replaces.is_none()
            && (self.schedule_generation == 1) == self.cutover.is_none()
            && self.cutover.is_some() == self.previous_cursor.is_some()
            && [self.cutover, self.enabled_after, self.last_clock]
                .into_iter()
                .flatten()
                .all(Proof::valid)
            && self
                .pin
                .definition
                .schedule
                .initial_index(&self.pin.zone)
                .is_ok_and(|first| self.cursor >= first)
            && (self.mode != AntMode::Enabled || self.enabled_after.is_some())
            && self.recent.len() <= RECENT
            && self.recent.windows(2).all(|rows| {
                (rows[0].schedule_generation, rows[0].scheduled_unix_ms)
                    < (rows[1].schedule_generation, rows[1].scheduled_unix_ms)
            })
            && self
                .recent
                .iter()
                .all(|item| item.valid(&self.ant_incarnation, self.schedule_generation))
            && self.active.as_ref().is_none_or(|item| {
                item.outcome == Outcome::Reserved
                    && item.schedule_generation == self.schedule_generation
                    && item.valid(&self.ant_incarnation, self.schedule_generation)
            })
    }

    fn project(&self) -> Result<&str> {
        self.pin
            .definition
            .inputs
            .get("subject")
            .ok_or("Collection needs a Project")?
            .as_text()
    }

    fn scenario_destination(&self) -> Option<&str> {
        let bundle = &self.pin.scenario.bundle;
        Some(
            &bundle
                .definitions
                .get(&bundle.root)?
                .authority
                .grants
                .iter()
                .next()?
                .destination,
        )
    }

    fn exact_scenario(&self) -> bool {
        self.scenario_destination().is_some_and(|destination| {
            self.pin.scenario.bundle == report_collection::bundle(destination)
        }) && self.pin.definition.occurrence_inputs.is_empty()
    }

    fn verify_grant(&self) -> Result<usize> {
        let project = self.project()?;
        let inputs = &self.pin.definition.inputs;
        let destination = crate::report::destination(project)?;
        require(
            self.pin.scenario.bundle == report_collection::bundle(&destination),
            "Cluster registration requires the exact Report Collection Scenario",
        )?;
        require(
            Path::new(inputs["key"].as_text()?).is_absolute(),
            "Report collection key path must be absolute",
        )?;
        let body = inputs["body"].as_text()?;
        require(
            matches!(body, "." | "*"),
            "Cluster Ants require a per-occurrence batch (*) or collection only (.)",
        )?;
        let store = ProjectStore::open_read_only(&crate::xdg_state_root()?, project)?;
        let grant_id = inputs["revision"].as_text()?;
        let collection = Collection::open(&store, grant_id).map_err(|error| {
            format!("Owner must install the exact Report collection grant. {error}")
        })?;
        Ok(collection.analysis_budget())
    }

    fn prepare(profile: &Profile, pin: AntPin, overlap: Overlap) -> Result<Self> {
        let mut record = Self::new(Self::profile_pin(profile)?, pin, 1, overlap)?;
        require(
            record.exact_scenario(),
            "Cluster registration requires the exact Report Collection Scenario",
        )?;
        record.analysis_budget = record.verify_grant()?;
        record.confirmation = record.confirmation()?;
        Ok(record)
    }

    pub(super) fn update_clock(&mut self, proof: Proof) -> super::Result<()> {
        if self
            .last_clock
            .is_some_and(|old| old.earliest_unix_ms > proof.latest_unix_ms)
        {
            return Err(Failure::ClockUncertain);
        }
        if self
            .last_clock
            .is_none_or(|old| proof.earliest_unix_ms >= old.earliest_unix_ms)
        {
            self.last_clock = Some(proof);
        }
        Ok(())
    }

    pub(super) fn last_clock_from(&mut self, previous: &Self, proof: Proof) -> super::Result<()> {
        self.last_clock = previous.last_clock;
        self.update_clock(proof)
    }

    pub(super) fn change(&mut self, mode: AntMode, proof: Option<Proof>) -> super::Result<()> {
        if mode == AntMode::Enabled {
            let proof = proof.ok_or(Failure::ClockUncertain)?;
            self.update_clock(proof)?;
            self.enabled_after = Some(proof);
        }
        self.mode = mode;
        Ok(())
    }

    fn binds(&self, proposed: &Self) -> bool {
        self.pin == proposed.pin
            && self.analysis_budget == proposed.analysis_budget
            && self.overlap == proposed.overlap
    }

    fn replacement(mut self, previous: &Self, proof: Proof) -> Result<Self> {
        require(
            self.project()? == previous.project()?,
            "Owner must register a different Ant ID for a different Project",
        )?;
        self.schedule_generation = previous
            .schedule_generation
            .checked_add(1)
            .ok_or("Ant schedule generation exhausted")?;
        self.replaces = Some(previous.confirmation.clone());
        self.confirmation = self.confirmation()?;
        self.mode = AntMode::Paused;
        self.recent.clone_from(&previous.recent);
        self.last_clock = previous.last_clock;
        self.update_clock(proof).map_err(message)?;
        self.cutover = Some(proof);
        self.previous_cursor = Some(previous.cursor);
        let schedule = &self.pin.definition.schedule;
        // Start the new generation strictly beyond the possible cutover interval.
        if proof.latest_unix_ms >= schedule.start() {
            self.cursor = match schedule {
                af_scenario::schedule::Schedule::Daily { .. } => self
                    .pin
                    .zone
                    .local_day((proof.latest_unix_ms / 1000) as i64)?,
                af_scenario::schedule::Schedule::Interval {
                    seconds,
                    start_unix_ms,
                } => ((proof.latest_unix_ms - start_unix_ms) / seconds.saturating_mul(1000)) as i64,
            };
            if schedule.due(&self.pin.zone, self.cursor)?.0 <= proof.latest_unix_ms {
                self.cursor += 1;
            }
        }
        Ok(self)
    }

    pub(super) fn due(&mut self, proof: Proof) -> super::Result<Option<(Occurrence, Option<Run>)>> {
        self.update_clock(proof)?;
        let schedule = &self.pin.definition.schedule;
        let (mut scheduled, mut gap) = schedule
            .due(&self.pin.zone, self.cursor)
            .map_err(|_| Failure::InvalidInput)?;
        if scheduled < schedule.start() {
            self.cursor += 1;
            (scheduled, gap) = schedule
                .due(&self.pin.zone, self.cursor)
                .map_err(|_| Failure::InvalidInput)?;
        }
        if scheduled > proof.earliest_unix_ms {
            return Ok(None);
        }
        // A gap has no UTC instant. Its marker must not share the transition instant
        // with a real occurrence (for example midnight after a skipped calendar day).
        if gap {
            scheduled = scheduled.saturating_sub(1);
        }
        let exec = &self.pin.definition.execution;
        let outcome = if gap {
            Outcome::SkippedMissingTime
        } else if self.mode == AntMode::Disabled {
            Outcome::SkippedDisabled
        } else if self.mode == AntMode::Paused
            || self
                .enabled_after
                .is_some_and(|at| scheduled <= at.latest_unix_ms)
        {
            Outcome::SkippedPaused
        } else if proof.earliest_unix_ms.saturating_sub(scheduled) > exec.lateness_ms {
            Outcome::SkippedMissed
        } else if proof.latest_unix_ms.saturating_sub(scheduled) > exec.lateness_ms {
            return Ok(None);
        } else if self.active.is_some() {
            match self.overlap {
                Overlap::Skip => Outcome::SkippedBusy,
                Overlap::Forbid => Outcome::RejectedOverlap,
                Overlap::Queue => return Ok(None),
            }
        } else {
            Outcome::Reserved
        };
        let mut item = self.occurrence(scheduled, proof, outcome)?;
        let run = if outcome == Outcome::Reserved {
            let id = run_id(&item.id);
            let mut run = Run::new(
                &AfHost,
                id.clone(),
                self.pin.scenario.clone(),
                self.pin.definition.inputs.clone(),
                exec.per_run.clone(),
                proof.earliest_unix_ms,
                Some(self.pin.definition.id.clone()),
            )
            .map_err(|_| Failure::InvalidInput)?;
            run.execution_id.clone_from(&item.id);
            run.prepare(&AfHost, proof.earliest_unix_ms)
                .map_err(|_| Failure::InvalidInput)?
                .ok_or(Failure::InvalidInput)?;
            item.reservation = Some(Reservation {
                run_id: id,
                reserved_tokens: exec.per_run.max_tokens,
                analysis_budget: self.analysis_budget,
            });
            Some(run)
        } else {
            None
        };
        self.cursor += 1;
        Ok(Some((item, run)))
    }

    fn occurrence(
        &self,
        scheduled: u64,
        proof: Proof,
        outcome: Outcome,
    ) -> super::Result<Occurrence> {
        let id = occurrence_id(&self.ant_incarnation, self.schedule_generation, scheduled)
            .map_err(|_| Failure::InvalidInput)?;
        Ok(Occurrence {
            schema: OCCURRENCE.into(),
            id,
            schedule_generation: self.schedule_generation,
            scheduled_unix_ms: scheduled,
            proof,
            outcome,
            reservation: None,
        })
    }

    pub(super) fn remember(&mut self, item: Occurrence) {
        self.recent.retain(|old| old.id != item.id);
        self.recent.push(item);
        self.recent
            .sort_by_key(|item| (item.schedule_generation, item.scheduled_unix_ms));
        if self.recent.len() > RECENT {
            self.recent.remove(0);
        }
    }

    pub(super) fn validates_run(&self, item: &Occurrence, run: &Run) -> bool {
        item.reservation.as_ref().is_some_and(|r| {
            r.run_id == run.id
                && r.analysis_budget == self.analysis_budget
                && r.reserved_tokens == run.limits.max_tokens
        }) && run.created_unix_ms == item.proof.earliest_unix_ms
            && run.execution_id == item.id
            && run.dispatches == 1
            && run.ant.as_deref() == Some(&self.pin.definition.id)
            && run.pin == self.pin.scenario
            && run.limits == self.pin.definition.execution.per_run
            && run.validate(&AfHost).is_ok()
            && run.frames["root"].inputs == self.pin.definition.inputs
    }
}

fn message(error: Failure) -> String {
    match error {
        Failure::Ambiguous => "Cluster Ant transaction acknowledgement lost. Inspect or retry the same operation.".into(),
        Failure::Conflict => "Cluster Ant state changed. Ask the owner to review a changed pin or retry inspection.".into(),
        Failure::ClockUncertain => "Cluster Ant clock uncertainty is outside the safe bound. Restore trusted clock synchronization before retrying.".into(),
        Failure::AntBusy => "Cluster Ant has an active Run. Drive it to completion before replacing the schedule.".into(),
        _ => format!("Cluster Ant: {error:?}"),
    }
}

fn connected<T>(
    profile: &Profile,
    mut action: impl FnMut(&Client<'_>) -> super::Result<T>,
) -> Result<T> {
    Client::with(profile, None, |client| {
        client.membership()?;
        action(client)
    })
    .map_err(message)
}

pub(crate) fn plan(
    context: &str,
    pin: AntPin,
    overlap: Overlap,
    replace: bool,
) -> Result<Registration> {
    let profile = Profile::load(context).map_err(message)?;
    let proposed = Registration::prepare(&profile, pin, overlap)?;
    if replace {
        let current = connected(&profile, |client| {
            client.ant_show(&proposed.pin.definition.id)
        })?;
        require(
            !current.binds(&proposed),
            "Replacement needs a changed pin or overlap policy",
        )?;
        proposed.replacement(&current, clock::sample().map_err(message)?)
    } else {
        Ok(proposed)
    }
}

pub(crate) fn add(
    context: &str,
    pin: AntPin,
    overlap: Overlap,
    replace: bool,
    confirm: &str,
) -> Result<Registration> {
    let profile = Profile::load(context).map_err(message)?;
    let proposed = Registration::prepare(&profile, pin, overlap)?;
    let id = proposed.pin.definition.id.clone();
    if !replace {
        require(
            confirm == proposed.confirmation,
            "Owner must validate and confirm the exact cluster Ant registration",
        )?;
        return connected(&profile, |client| client.ant_add(&id, &proposed));
    }
    let current = connected(&profile, |client| client.ant_show(&id))?;
    if current.confirmation == confirm && current.binds(&proposed) {
        return Ok(current);
    }
    require(
        !current.binds(&proposed),
        "Replacement needs a changed pin or overlap policy",
    )?;
    let predecessor = current.confirmation.clone();
    let next = proposed.replacement(&current, clock::sample().map_err(message)?)?;
    require(
        confirm == next.confirmation,
        "Owner must validate and confirm the exact cluster Ant replacement",
    )?;
    connected(&profile, |client| {
        client.ant_replace(&id, &predecessor, &next)
    })
}

pub(crate) fn show(context: &str, ant_id: &str) -> Result<Registration> {
    name(ant_id)?;
    let profile = Profile::load(context).map_err(message)?;
    connected(&profile, |client| client.ant_show(ant_id))
}

pub(crate) fn show_occurrence(
    context: &str,
    ant_id: &str,
    occurrence: &str,
) -> Result<impl Serialize> {
    name(ant_id)?;
    require(
        af_contracts::is_digest(occurrence),
        "Invalid cluster Ant occurrence ID",
    )?;
    let profile = Profile::load(context).map_err(message)?;
    connected(&profile, |client| client.ant_occurrence(ant_id, occurrence))
}

pub(crate) fn change(context: &str, ant_id: &str, mode: AntMode) -> Result<Registration> {
    name(ant_id)?;
    let profile = Profile::load(context).map_err(message)?;
    let old = connected(&profile, |client| client.ant_show(ant_id))?;
    let proof = if mode == AntMode::Enabled && old.mode != mode {
        require(
            old.verify_grant()? == old.analysis_budget,
            "Owner must confirm the active collection grant",
        )?;
        Some(clock::sample().map_err(message)?)
    } else {
        None
    };
    let record = connected(&profile, |client| {
        client.ant_change(ant_id, &old.confirmation, mode, proof)
    })?;
    if mode != AntMode::Enabled {
        drain(&record)?;
    }
    Ok(record)
}

fn drain(record: &Registration) -> Result<()> {
    // Acknowledgement drains any data-plane call that passed the old authority check.
    // Every controller uses the single pinned destination and its Project Store lock.
    let destination = crate::report::destination(record.project()?)?;
    require(
        record.scenario_destination() == Some(&destination),
        "Stop recorded. Collection drain requires the pinned destination Store.",
    )?;
    ProjectStore::open_read_only(&crate::xdg_state_root()?, record.project()?)
        .map_err(|error| format!("Stop recorded. Collection drain is unconfirmed. {error}"))?;
    Ok(())
}

pub(crate) fn cancel_active(
    context: &str,
    ant_id: &str,
    child_id: &str,
    reason: &str,
) -> Result<Registration> {
    name(ant_id)?;
    af_scenario::contract::text(reason)?;
    require(
        reason.len() <= 1024,
        "Cluster Ant cancellation reason is too large",
    )?;
    let digest = child_id
        .strip_prefix("ant-")
        .ok_or("Invalid cluster Ant child Run ID")?;
    let occurrence = format!("sha256:{digest}");
    require(
        af_contracts::is_digest(&occurrence),
        "Invalid cluster Ant child Run ID",
    )?;
    let profile = Profile::load(context).map_err(message)?;
    let record = connected(&profile, |client| {
        client.ant_cancel(ant_id, &occurrence, reason)
    })?;
    drain(&record)?;
    Ok(record)
}

pub(crate) fn tick(context: &str, ant_id: Option<&str>) -> Result<Vec<Registration>> {
    let profile = Profile::load(context).map_err(message)?;
    let ids = if let Some(id) = ant_id {
        name(id)?;
        vec![id.to_owned()]
    } else {
        connected(&profile, |client| client.ant_ids())?
    };
    ids.iter().map(|id| tick_one(&profile, id)).collect()
}

fn tick_one(profile: &Profile, id: &str) -> Result<Registration> {
    let before = connected(profile, |client| client.ant_show(id))?;
    if before.mode == AntMode::Enabled && before.active.is_none() {
        require(
            before.verify_grant()? == before.analysis_budget,
            "Owner must confirm the active collection grant",
        )?;
    }
    let proof = clock::sample().map_err(message)?;
    let (record, work) = connected(profile, |client| {
        client.ant_tick(id, &before.confirmation, proof)
    })?;
    let Some((item, mut run)) = work else {
        return Ok(record);
    };
    if record.mode != AntMode::Enabled {
        return Ok(record);
    }
    let at = proof.earliest_unix_ms.max(run.updated_unix_ms);
    require(
        at <= proof.latest_unix_ms,
        &message(Failure::ClockUncertain),
    )?;
    let expired = at >= run.created_unix_ms + run.limits.max_wall_ms;
    let preparation_time = if expired { run.updated_unix_ms } else { at };
    if let Some(dispatch) = run.prepare(&AfHost, preparation_time)? {
        let Kind::Action { grant, .. } = &dispatch.definition.operation else {
            return Err("Cluster Ant child departed from Report Collection".into());
        };
        if expired {
            // A controller may have committed collection and lost its acknowledgement
            // before quorum recovered. A read-only replay can settle after the wall bound.
            if let Some(evidence) = crate::report::recorded_action_evidence(&dispatch, grant)? {
                report_collection::settle(&AfHost, &mut run, &dispatch, evidence)?;
                run.updated_unix_ms = at;
            } else {
                run.prepare(&AfHost, at)?;
            }
        } else {
            let result = crate::report::run_action_guarded(
                &run,
                &dispatch,
                grant,
                &AtomicBool::new(false),
                || {
                    require(
                        crate::interrupt::received().is_none(),
                        "Cluster Ant drive interrupted",
                    )?;
                    connected(profile, |client| client.ant_authorize(id, &item))
                },
            );
            let evidence = match result {
                Ok(Some(evidence)) => evidence,
                Ok(None) => return connected(profile, |client| client.ant_show(id)),
                Err(error) => {
                    let current = connected(profile, |client| client.ant_show(id))?;
                    if current.mode != AntMode::Enabled || current.active.as_ref() != Some(&item) {
                        return Ok(current);
                    }
                    return Err(error);
                }
            };
            report_collection::settle(&AfHost, &mut run, &dispatch, evidence)?;
        }
    }
    require(
        matches!(run.status, Status::Succeeded | Status::Failed),
        "Cluster Ant Run remains active",
    )?;
    connected(profile, |client| client.ant_settle(id, &item, &run))
}
#[cfg(test)]
mod tests {
    use super::*;
    use af_scenario::{
        contract::{Datum, Policy},
        schedule::{Ant, Execution, Schedule, Skip},
    };
    use serde_json::Value;
    use std::path::PathBuf;

    fn fixture(schedule: Schedule, overlap: Overlap) -> (Profile, Registration) {
        let destination = "/private/report-collection";
        let scenario = report_collection::bundle(destination);
        let ant = Ant {
            schema: "af/ant@12".into(),
            id: "reports".into(),
            execution: Execution {
                overlap: Skip::Skip,
                missed: Skip::Skip,
                lateness_ms: 500,
                per_run: scenario.definitions[&scenario.root].limits.clone(),
                rolling_tokens: 0,
                rolling_window_ms: 60_000,
            },
            scenario,
            inputs: [
                ("subject", "project"),
                ("revision", "grant"),
                ("key", "/private/key"),
                ("body", "*"),
            ]
            .into_iter()
            .map(|(port, value)| (port.into(), Datum::Text(value.into())))
            .collect(),
            occurrence_inputs: Default::default(),
            schedule,
            owner: "owner".into(),
            notification: "inbox".into(),
        };
        let policy = Policy {
            schema: "af/scenario-policy@8".into(),
            adapters: Default::default(),
            task_plans: Default::default(),
            task_templates: Default::default(),
            decision_keys: Default::default(),
            nightly_releases: Default::default(),
            performance_publications: Default::default(),
            file_roots: [destination.into()].into(),
            implementation_startup: None,
        };
        let pin = AntPin::new(&AfHost, ant, policy).unwrap();
        let profile: Profile = serde_json::from_value(crate::cluster::tests::profile()).unwrap();
        let registration = Registration::new(
            Registration::profile_pin(&profile).unwrap(),
            pin,
            3,
            overlap,
        )
        .unwrap();
        (profile, registration)
    }

    const INTERVAL: Schedule = Schedule::Interval {
        seconds: 60,
        start_unix_ms: 10_000,
    };

    fn at(ms: u64) -> Proof {
        Proof {
            earliest_unix_ms: ms,
            latest_unix_ms: ms + 10,
        }
    }

    #[test]
    fn pause_cursor_overlap_and_replacement_do_not_duplicate_reservations() {
        let (profile, mut state) = fixture(INTERVAL, Overlap::Skip);
        state.change(AntMode::Enabled, Some(at(9_900))).unwrap();
        assert!(state.due(at(9_999)).unwrap().is_none());
        let (first, run) = state.due(at(10_000)).unwrap().unwrap();
        assert_eq!(first.outcome, Outcome::Reserved);
        assert!(state.validates_run(&first, &run.unwrap()));
        state.active = Some(first.clone());
        let mut forbid = state.clone();
        forbid.overlap = Overlap::Forbid;
        let (overlap, no_run) = forbid.due(at(70_000)).unwrap().unwrap();
        assert_eq!(overlap.outcome, Outcome::RejectedOverlap);
        assert!(no_run.is_none());
        let mut queue = state.clone();
        queue.overlap = Overlap::Queue;
        assert!(queue.due(at(70_000)).unwrap().is_none());
        assert_eq!(queue.cursor, 1);
        let (busy, no_run) = state.due(at(70_000)).unwrap().unwrap();
        assert_eq!(busy.outcome, Outcome::SkippedBusy);
        assert!(no_run.is_none());
        state.remember(first);
        state.remember(busy);
        assert!(state.validate(&profile, "reports"));

        state.change(AntMode::Paused, None).unwrap();
        state.active = None;
        let (paused, no_run) = state.due(at(130_000)).unwrap().unwrap();
        assert_eq!(paused.outcome, Outcome::SkippedPaused);
        assert!(no_run.is_none());
        state.remember(paused);
        assert_eq!(state.due(at(120_000)), Err(Failure::ClockUncertain));

        let (_, proposal) = fixture(INTERVAL, Overlap::Queue);
        let mut replacement = proposal.replacement(&state, at(190_000)).unwrap();
        assert_eq!(replacement.ant_incarnation, state.ant_incarnation);
        assert_eq!(replacement.schedule_generation, 2);
        assert_eq!(replacement.cursor, 4);
        assert_eq!(replacement.recent, state.recent);
        replacement
            .change(AntMode::Enabled, Some(at(200_000)))
            .unwrap();
        let (first_new, _) = replacement.due(at(250_000)).unwrap().unwrap();
        assert_eq!(first_new.schedule_generation, 2);
        assert_eq!(first_new.outcome, Outcome::Reserved);
    }

    #[test]
    fn daily_schedule_records_gap_and_uses_first_fold_instant() {
        // America/New_York skips 02:30 local on 2026-03-08, and repeats 01:30
        // local on 2026-11-01 (05:30 UTC and 06:30 UTC).
        for (day, hour, expected) in [
            (20_520, 2, Outcome::SkippedMissingTime),
            (20_758, 1, Outcome::Reserved),
        ] {
            let zone = af_scenario::schedule::Zone::load("America/New_York").unwrap();
            let start_unix_ms = day as u64 * 86_400_000 + 18_000_000;
            let (_, mut ant) = fixture(
                Schedule::Daily {
                    timezone: "America/New_York".into(),
                    hour,
                    minute: 30,
                    start_unix_ms,
                },
                Overlap::Skip,
            );
            assert_eq!(ant.cursor, day);
            let (due, _) = ant.pin.definition.schedule.due(&zone, day).unwrap();
            if hour == 1 {
                assert_eq!(due, day as u64 * 86_400_000 + 19_800_000);
            }
            ant.change(AntMode::Enabled, Some(at(due - 100))).unwrap();
            let (item, _) = ant.due(at(due)).unwrap().unwrap();
            assert_eq!(item.outcome, expected);
            assert!(ant.due(at(due + 3_600_000)).unwrap().is_none());
        }
    }

    #[test]
    fn etcd_replays_one_reserved_child_across_a_lost_reply_and_leader_change() {
        use std::{
            fs,
            io::Write,
            os::unix::fs::PermissionsExt,
            process::{Command, Stdio},
        };

        const ROOT: &str = "AF_TEST_CLUSTER_ANT_WIRE";
        let (mut profile, initial) = fixture(INTERVAL, Overlap::Skip);
        let Some(path) = std::env::var_os(ROOT).map(PathBuf::from) else {
            let scratch = tempfile::tempdir().unwrap();
            let path = scratch.path();
            let source = std::env::var_os("AF_WORKSPACE_ROOT")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../.."));
            let curl = path.join("curl");
            fs::copy(
                source.join("scripts/durability-e2e/cluster_metadata_fixture.py"),
                &curl,
            )
            .unwrap();
            fs::set_permissions(&curl, fs::Permissions::from_mode(0o700)).unwrap();
            let state = serde_json::json!({
                "voters": profile.voters, "cluster_id": profile.cluster_id, "term": 1,
                "leader": "a", "revision": 1, "compact": 0, "rows": {},
            });
            fs::write(curl.with_extension("json"), state.to_string()).unwrap();
            let path_env =
                std::env::join_paths([path, Path::new("/usr/bin"), Path::new("/bin")]).unwrap();
            let child = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "cluster::ant::tests::etcd_replays_one_reserved_child_across_a_lost_reply_and_leader_change"])
                .env(ROOT, path)
                .env("PATH", path_env)
                .output().unwrap();
            assert!(
                child.status.success(),
                "{}",
                String::from_utf8_lossy(&child.stdout)
            );
            return;
        };
        profile.tls.ca = path.join("ca");
        profile.tls.certificate = path.join("certificate");
        profile.tls.private_key = path.join("private-key");
        for file in [
            &profile.tls.ca,
            &profile.tls.certificate,
            &profile.tls.private_key,
        ] {
            fs::write(file, "").unwrap();
        }
        let control = |verb: &str, packet: Value| {
            let mut child = Command::new(path.join("curl"))
                .arg(verb)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            child
                .stdin
                .take()
                .unwrap()
                .write_all(packet.to_string().as_bytes())
                .unwrap();
            let reply = child.wait_with_output().unwrap();
            assert!(reply.status.success());
            serde_json::from_slice::<Value>(&reply.stdout).unwrap()
        };
        Client::with(&profile, None, |client| {
            client.membership()?;
            client.attach(None)
        })
        .unwrap();
        let confirmation = &initial.confirmation;
        Client::with(&profile, None, |client| {
            client.ant_add("reports", &initial)?;
            client.ant_change("reports", confirmation, AntMode::Enabled, Some(at(9_900)))
        })
        .unwrap();
        control(
            "arm_reply_loss",
            serde_json::json!({
                "operation":"occurrence", "commit":true,
                "key_prefix": profile.key("ant-occurrences/"),
            }),
        );
        let lost = Client::with(&profile, None, |client| {
            client.ant_tick("reports", confirmation, at(10_000))
        });
        assert_eq!(lost, Err(Failure::Ambiguous));
        assert_eq!(
            control("disarm_reply_loss", serde_json::json!({}))["forwarded"],
            true
        );
        control("isolate_leader", serde_json::json!({"voter":"a"}));
        Client::with(&profile, None, |client| {
            let (record, work) = client.ant_tick("reports", confirmation, at(10_020))?;
            let (item, run) = work.unwrap();
            assert_eq!(record.cursor, 1);
            assert_eq!(record.active, Some(item.clone()));
            assert_eq!(run.dispatches, 1);
            client.ant_authorize("reports", &item)?;
            client.ant_change("reports", confirmation, AntMode::Paused, None)?;
            assert_eq!(
                client.ant_authorize("reports", &item),
                Err(Failure::Unauthorized)
            );
            assert_eq!(
                client
                    .ant_tick("reports", confirmation, at(10_030))?
                    .1
                    .unwrap()
                    .1,
                run
            );
            client.ant_cancel("reports", &item.id, "fixture stop")?;
            client.ant_cancel("reports", &item.id, "fixture stop")?;
            assert_eq!(
                client.ant_occurrence("reports", &item.id)?.outcome,
                Outcome::Cancelled
            );
            assert!(client.ant_show("reports")?.active.is_none());
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn registration_binds_cluster_scope_and_has_a_closed_schema() {
        let (mut profile, mut registration) = fixture(INTERVAL, Overlap::Skip);
        assert!(registration.validate(&profile, "reports"));
        profile.tls.private_key = "/controller-two/key".into();
        assert!(registration.validate(&profile, "reports"));
        profile.generation = "after-restore".into();
        assert!(!registration.validate(&profile, "reports"));

        let schemas = std::env::var_os("AF_WORKSPACE_ROOT")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../.."))
            .join("schemas");
        let read_schema = |file: &str| -> Value {
            serde_json::from_slice(&std::fs::read(schemas.join(file)).unwrap()).unwrap()
        };
        let mut registry = jsonschema::Registry::new();
        for file in [
            "ant-pin-v13.json",
            "cluster-ant-occurrence-v1.json",
            "implementation-startup-scope-v2.json",
            "scenario-v12.json",
            "task-primitives-v1.json",
            "task-result-contracts-v1.json",
            "task-revision-contracts-v1.json",
        ] {
            let schema = read_schema(file);
            let identity = schema["$id"].as_str().unwrap().to_owned();
            registry = registry
                .add(identity, jsonschema::Resource::from_contents(schema))
                .unwrap();
        }
        let validator = jsonschema::options()
            .with_registry(&registry.prepare().unwrap())
            .build(&read_schema("cluster-ant-registration-v2.json"))
            .unwrap();
        registration
            .change(AntMode::Enabled, Some(at(9_900)))
            .unwrap();
        let (item, run) = registration.due(at(10_000)).unwrap().unwrap();
        assert!(registration.validates_run(&item, &run.unwrap()));
        registration.active = Some(item.clone());
        registration.remember(item);
        let mut wire = serde_json::to_value(&registration).unwrap();
        assert!(validator.is_valid(&wire), "{:?}", validator.validate(&wire));
        assert_eq!(
            serde_json::from_value::<Registration>(wire.clone()).unwrap(),
            registration
        );
        wire["mode"] = serde_json::json!("unknown");
        assert!(!validator.is_valid(&wire));
        assert!(serde_json::from_value::<Registration>(wire).is_err());
    }
}
