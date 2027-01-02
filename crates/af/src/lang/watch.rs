//! Read-only TUI live view for AFL runs (`af lang watch <run-id>`).
//!
//! Displays active steps, barriers, pending/resolved decisions, durable memory, grants,
//! monitors, and the recursive subrun tree directly from the local `afl/store@24` without
//! mutating store state. Supports a non-interactive `--once` snapshot render mode for
//! deterministic scripting and tests.

use std::fmt::Write as _;
use std::io::{self, IsTerminal, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use afl_engine::storage::{DecisionDisposition, EffectStateKind, RunSnapshot, Store, SubrunNode};

use super::lifecycle::{TERMINAL_FRAME, observed_outcome};
use clap::Args;
use serde::Serialize;

#[derive(Debug, Args)]
pub(crate) struct WatchArgs {
    /// Identifier of the admitted run to watch
    pub(crate) run_id: String,
    /// Render a single snapshot and exit without entering the live refresh loop
    #[arg(long, conflicts_with = "jsonl")]
    pub(crate) once: bool,
    /// Emit the read-only run snapshot as machine-readable JSON
    #[arg(long, conflicts_with = "jsonl")]
    pub(crate) json: bool,
    /// Stream one compact `afl/status@1` JSON line per observed state change until terminal
    #[arg(long, conflicts_with_all = ["json", "once"])]
    pub(crate) jsonl: bool,
    /// Refresh interval in milliseconds for live terminal updates
    #[arg(long, default_value_t = 500)]
    pub(crate) interval_ms: u64,
    /// Optional explicit path to an afl/store@24 SQLite store
    #[arg(long)]
    pub(crate) store: Option<PathBuf>,
}

#[derive(Debug, Serialize)]
struct WatchDocument<'a> {
    schema: &'static str,
    status: &'a str,
    snapshot: &'a RunSnapshot,
}

/// Entrypoint for `af lang watch <run-id>`.
pub(crate) fn run(args: &WatchArgs) -> i32 {
    let store_path = match resolve_store_path(args.store.as_deref()) {
        Ok(path) => path,
        Err(message) => {
            return super::fail("watch", Path::new(&args.run_id), args.json, &message, 3);
        }
    };

    if args.once || args.json {
        return match load_snapshot(&store_path, &args.run_id) {
            Ok((snapshot, status)) => {
                emit_snapshot(&snapshot, status, args.json);
                0
            }
            Err(message) => super::fail("watch", Path::new(&args.run_id), args.json, &message, 3),
        };
    }

    if args.jsonl {
        let stop = AtomicBool::new(false);
        let interval = Duration::from_millis(args.interval_ms.clamp(50, 60_000));
        return crate::interrupt::forwarding(&stop, || {
            let mut last_line: Option<String> = None;
            loop {
                match load_snapshot(&store_path, &args.run_id) {
                    Ok((snapshot, status)) => {
                        let line = match serde_json::to_string(&jsonl_status_doc(&snapshot, status))
                        {
                            Ok(s) => s,
                            Err(err) => {
                                eprintln!("watch: failed to serialize status: {err}");
                                return 1;
                            }
                        };
                        if last_line.as_deref() != Some(line.as_str()) {
                            let mut out = io::stdout().lock();
                            match writeln!(out, "{line}").and_then(|()| out.flush()) {
                                Ok(()) => {}
                                Err(err) if err.kind() == io::ErrorKind::BrokenPipe => return 0,
                                Err(err) => {
                                    eprintln!("watch: write error: {err}");
                                    return 1;
                                }
                            }
                            last_line = Some(line);
                        }
                        if is_terminal_status(status) {
                            return 0;
                        }
                    }
                    Err(message) => {
                        eprintln!("watch: {message}");
                        return 3;
                    }
                }
                if stop.load(Ordering::Relaxed) {
                    return 0;
                }
                std::thread::sleep(interval);
                if stop.load(Ordering::Relaxed) {
                    return 0;
                }
            }
        });
    }

    let stop = AtomicBool::new(false);
    let interval = Duration::from_millis(args.interval_ms.clamp(50, 60_000));
    let is_tty = io::stdout().is_terminal();

    crate::interrupt::forwarding(&stop, || {
        loop {
            match load_snapshot(&store_path, &args.run_id) {
                Ok((snapshot, status)) => {
                    let rendered = render_snapshot(&snapshot, status);
                    let mut out = io::stdout().lock();
                    if is_tty {
                        let _ = write!(out, "\x1b[2J\x1b[H");
                    }
                    let _ = write!(out, "{rendered}");
                    if is_terminal_status(status) {
                        let _ = writeln!(out, "Run reached terminal state `{status}`.");
                        let _ = out.flush();
                        return 0;
                    }
                    if is_tty {
                        let _ = writeln!(
                            out,
                            "Watching every {}ms (read-only) — press Ctrl-C to stop.",
                            interval.as_millis()
                        );
                    }
                    let _ = out.flush();
                }
                Err(message) => {
                    return super::fail("watch", Path::new(&args.run_id), false, &message, 3);
                }
            }

            if stop.load(Ordering::Relaxed) {
                return 0;
            }
            std::thread::sleep(interval);
            if stop.load(Ordering::Relaxed) {
                return 0;
            }
        }
    })
}

fn resolve_store_path(explicit: Option<&Path>) -> Result<PathBuf, String> {
    if let Some(path) = explicit {
        return Ok(path.to_path_buf());
    }
    let state = crate::xdg_state_root()?.join("afl");
    Ok(state.join("runs.sqlite"))
}

/// Opens the store strictly read-only and reads a complete `RunSnapshot` without mutating any rows.
fn load_snapshot(store_path: &Path, run_id: &str) -> Result<(RunSnapshot, &'static str), String> {
    let store = Store::open_readonly(store_path).map_err(|error| error.to_string())?;
    store
        .inspect_run_with(run_id, |snapshot| {
            let outcome = observed_outcome(&store, &snapshot).map_err(|error| error.message)?;
            let status = if let Some(outcome) = outcome {
                outcome.status_label()
            } else if snapshot
                .decisions
                .iter()
                .any(|decision| decision.status == DecisionDisposition::Pending)
            {
                "waiting_decision"
            } else {
                "running"
            };
            Ok((snapshot, status))
        })
        .map_err(|error| error.to_string())?
        .ok_or_else(|| format!("run `{run_id}` was not found"))?
}

fn emit_snapshot(snapshot: &RunSnapshot, status: &'static str, json: bool) {
    if json {
        let doc = WatchDocument {
            schema: "afl/watch@1",
            status,
            snapshot,
        };
        if let Ok(serialized) = serde_json::to_string_pretty(&doc) {
            println!("{serialized}");
        }
    } else {
        let rendered = render_snapshot(snapshot, status);
        print!("{rendered}");
    }
}

fn is_terminal_status(status: &str) -> bool {
    matches!(status, "succeeded" | "cancelled" | "escalated" | "failed")
}

fn jsonl_status_doc(snapshot: &RunSnapshot, status: &'static str) -> serde_json::Value {
    let active_frames: Vec<&str> = snapshot
        .checkpoints
        .iter()
        .map(|cp| cp.frame.as_str())
        .filter(|frame| *frame != TERMINAL_FRAME)
        .collect();
    let pending_decisions: Vec<serde_json::Value> = snapshot
        .decisions
        .iter()
        .filter(|d| matches!(d.status, DecisionDisposition::Pending))
        .map(|d| {
            serde_json::json!({
                "frame": d.frame.as_str(),
                "step_id": d.step_id,
                "nonce": d.nonce,
            })
        })
        .collect();
    let workflow_id = serde_json::from_slice::<serde_json::Value>(&snapshot.header_bytes)
        .ok()
        .and_then(|v| {
            v.get("workflow_id")
                .or_else(|| v.get("workflow"))
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or_default();
    serde_json::json!({
        "schema": "afl/status@1",
        "run_id": snapshot.run_id,
        "workflow_id": workflow_id,
        "pin_digest": snapshot.pin_digest,
        "status": status,
        "active_frames": active_frames,
        "pending_decisions": pending_decisions,
    })
}

/// Deterministically renders a human-readable TUI snapshot of an AFL run.
fn render_snapshot(snapshot: &RunSnapshot, status: &str) -> String {
    let mut out = String::new();
    let safe = crate::terminal_text;

    let _ = writeln!(out, "=== AFL Run Watch ===");
    let _ = writeln!(out, "Run:    {}", safe(&snapshot.run_id));
    let _ = writeln!(out, "Status: {status}");
    let _ = writeln!(out, "Pin:    {}", safe(&snapshot.pin_digest));

    // 1. Steps / Checkpoints & Effects
    let step_checkpoints: Vec<_> = snapshot
        .checkpoints
        .iter()
        .filter(|cp| cp.frame.as_str() != TERMINAL_FRAME)
        .collect();
    let _ = writeln!(
        out,
        "\n[Steps] ({} checkpoints, {} effects)",
        step_checkpoints.len(),
        snapshot.effects.len()
    );
    if step_checkpoints.is_empty() && snapshot.effects.is_empty() {
        let _ = writeln!(out, "  (none)");
    } else {
        for cp in &step_checkpoints {
            let _ = writeln!(
                out,
                "  checkpoint  {}  ({} bytes)",
                safe(cp.frame.as_str()),
                cp.bytes.len()
            );
        }
        for eff in &snapshot.effects {
            let state = match eff.state {
                EffectStateKind::Reserved => "reserved",
                EffectStateKind::Absent => "absent",
                EffectStateKind::Ambiguous => "ambiguous",
                EffectStateKind::Completed => "completed",
            };
            let _ = writeln!(
                out,
                "  effect      {}  op={}  state={state}  id={}",
                safe(eff.frame.as_str()),
                safe(&eff.op_id),
                safe(&eff.effect_id)
            );
        }
    }

    // 2. Barriers
    let _ = writeln!(out, "\n[Barriers] ({})", snapshot.barriers.len());
    if snapshot.barriers.is_empty() {
        let _ = writeln!(out, "  (none)");
    } else {
        for barrier in &snapshot.barriers {
            let frame = safe(barrier.frame.as_deref().unwrap_or("-"));
            let _ = writeln!(
                out,
                "  barrier     {}  epoch={}  frame={frame}",
                safe(&barrier.name),
                barrier.epoch
            );
        }
    }

    // 3. Decisions (pending vs resolved)
    let pending_count = snapshot
        .decisions
        .iter()
        .filter(|d| matches!(d.status, DecisionDisposition::Pending))
        .count();
    let resolved_count = snapshot.decisions.len().saturating_sub(pending_count);
    let _ = writeln!(
        out,
        "\n[Decisions] ({pending_count} pending, {resolved_count} resolved)"
    );
    if snapshot.decisions.is_empty() {
        let _ = writeln!(out, "  (none)");
    } else {
        for decision in &snapshot.decisions {
            let status_desc = match &decision.status {
                DecisionDisposition::Pending => "pending".to_string(),
                DecisionDisposition::Revoked => "revoked".to_string(),
                DecisionDisposition::Denied => "denied".to_string(),
                DecisionDisposition::Consumed {
                    receipt_id,
                    effect_id,
                    ..
                } => format!("consumed(receipt={receipt_id}, effect={effect_id})"),
            };
            let _ = writeln!(
                out,
                "  decision    step={}  frame={}  op={}  choice={}  status={}",
                safe(&decision.step_id),
                safe(decision.frame.as_str()),
                safe(&decision.op_id),
                safe(&decision.consuming_choice),
                safe(&status_desc)
            );
        }
    }

    // 4. Durable Memory
    let _ = writeln!(out, "\n[Memory] ({})", snapshot.memory.len());
    if snapshot.memory.is_empty() {
        let _ = writeln!(out, "  (none)");
    } else {
        for mem in &snapshot.memory {
            let _ = writeln!(
                out,
                "  {}  name={}  version={}  epoch={}  seq={}",
                safe(&mem.kind),
                safe(&mem.memory_name),
                mem.version,
                mem.join_barrier_epoch,
                mem.seq
            );
        }
    }

    // 5. Grants & Monitors
    let _ = writeln!(
        out,
        "\n[Grants & Monitors] ({} grants, {} monitors)",
        snapshot.grants.len(),
        snapshot.monitors.len()
    );
    if snapshot.grants.is_empty() && snapshot.monitors.is_empty() {
        let _ = writeln!(out, "  (no typed runtime records)");
    } else {
        for grant in &snapshot.grants {
            let _ = writeln!(
                out,
                "  grant       {}  frame={}  state={}",
                safe(&grant.name),
                safe(&grant.frame),
                safe(&grant.state)
            );
        }
        for monitor in &snapshot.monitors {
            let _ = writeln!(
                out,
                "  monitor     {}  frame={}  state={}",
                safe(&monitor.name),
                safe(&monitor.frame),
                safe(&monitor.state)
            );
        }
    }

    // 6. Subrun Tree
    let _ = writeln!(out, "\n[Subruns] ({} direct)", snapshot.subruns.len());
    if snapshot.subruns.is_empty() {
        let _ = writeln!(out, "  (none)");
    } else {
        render_subrun_tree(&mut out, &snapshot.subruns, "  ");
    }

    out
}

fn render_subrun_tree(out: &mut String, nodes: &[SubrunNode], prefix: &str) {
    for (idx, node) in nodes.iter().enumerate() {
        let is_last = idx + 1 == nodes.len();
        let branch = if is_last { "└─ " } else { "├─ " };
        let frame = crate::terminal_text(node.parent_frame.as_deref().unwrap_or("-"));
        let _ = writeln!(
            out,
            "{prefix}{branch}{} (depth={}, frame={frame}, checkpoints={}, pending_decisions={})",
            crate::terminal_text(&node.run_id),
            node.depth,
            node.checkpoint_count,
            node.pending_decisions
        );
        if !node.children.is_empty() {
            let child_prefix = if is_last {
                format!("{prefix}   ")
            } else {
                format!("{prefix}│  ")
            };
            render_subrun_tree(out, &node.children, &child_prefix);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use afl_engine::storage::{
        BarrierRecord, CheckpointRecord, ConsumerBinding, DecisionDisposition, DecisionRecord,
        EffectKey, EffectRecord, EffectRequest, EffectStateKind, FrameKey, MemoryRecord,
        MemoryScopeKey, ResourceKind, ResourceRecord, RunHeader, Store, SubrunNode,
    };

    #[test]
    fn render_snapshot_displays_all_sections_deterministically() {
        let snapshot = RunSnapshot {
            run_id: "run-watch-001".to_string(),
            pin_digest: "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
                .to_string(),
            header_bytes: b"{}".to_vec(),
            checkpoints: vec![CheckpointRecord {
                frame: FrameKey::new("fk1:workflow/review").unwrap(),
                bytes: b"{\"ok\":true}".to_vec(),
            }],
            effects: vec![EffectRecord {
                authority_id: "auth-1".to_string(),
                effect_id: "eff-1".to_string(),
                idempotency_key: "idem-1".to_string(),
                frame: FrameKey::new("fk1:workflow/open_pr").unwrap(),
                op_id: "@af/git@1.open_pr".to_string(),
                state: EffectStateKind::Reserved,
                completed_bytes: None,
            }],
            decisions: vec![
                DecisionRecord {
                    frame: FrameKey::new("fk1:workflow/approve").unwrap(),
                    step_id: "approve_pr".to_string(),
                    nonce: "n1".to_string(),
                    expires_at_ms: 1_900_000_000_000,
                    consuming_choice: "approve".to_string(),
                    op_id: "@af/git@1.open_pr".to_string(),
                    status: DecisionDisposition::Pending,
                },
                DecisionRecord {
                    frame: FrameKey::new("fk1:workflow/prev_approve").unwrap(),
                    step_id: "approve_plan".to_string(),
                    nonce: "n0".to_string(),
                    expires_at_ms: 1_900_000_000_000,
                    consuming_choice: "approve".to_string(),
                    op_id: "@af/git@1.plan".to_string(),
                    status: DecisionDisposition::Consumed {
                        receipt_id: "rcpt-0".to_string(),
                        authority_id: "auth-0".to_string(),
                        effect_id: "eff-0".to_string(),
                    },
                },
            ],
            memory: vec![MemoryRecord {
                kind: "kv".to_string(),
                scope_key: MemoryScopeKey::for_run("run-watch-001")
                    .unwrap()
                    .as_str()
                    .to_string(),
                memory_name: "lab_notes".to_string(),
                seq: 1,
                version: 2,
                join_barrier_epoch: 1,
                canonical_frame_key: Some("fk1:workflow/review".to_string()),
                local_seq: 0,
                meta: "{}".to_string(),
            }],
            barriers: vec![BarrierRecord {
                name: "review_join".to_string(),
                epoch: 1,
                frame: Some("fk1:workflow/review".to_string()),
            }],
            grants: vec![ResourceRecord {
                kind: ResourceKind::Grant,
                frame: "fk1:workflow/notify_grant".to_string(),
                name: "notify_grant".to_string(),
                state: "active".to_string(),
            }],
            monitors: vec![ResourceRecord {
                kind: ResourceKind::Monitor,
                frame: "fk1:workflow/release_feed#poll".to_string(),
                name: "release_feed".to_string(),
                state: "polling".to_string(),
            }],
            subruns: vec![SubrunNode {
                run_id: "run-child-002".to_string(),
                parent_frame: Some("fk1:workflow/spawn".to_string()),
                pin_digest: Some(
                    "sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
                        .to_string(),
                ),
                depth: 1,
                checkpoint_count: 2,
                pending_decisions: 0,
                children: vec![SubrunNode {
                    run_id: "run-grandchild-003".to_string(),
                    parent_frame: Some("fk1:child/spawn".to_string()),
                    pin_digest: None,
                    depth: 2,
                    checkpoint_count: 0,
                    pending_decisions: 0,
                    children: Vec::new(),
                }],
            }],
        };

        let rendered_1 = render_snapshot(&snapshot, "waiting_decision");
        let rendered_2 = render_snapshot(&snapshot, "waiting_decision");
        assert_eq!(
            rendered_1, rendered_2,
            "render_snapshot must be deterministic"
        );

        for expected in [
            "=== AFL Run Watch ===",
            "Run:    run-watch-001",
            "Status: waiting_decision",
            "[Steps] (1 checkpoints, 1 effects)",
            "fk1:workflow/review",
            "@af/git@1.open_pr",
            "[Barriers] (1)",
            "review_join  epoch=1",
            "[Decisions] (1 pending, 1 resolved)",
            "step=approve_pr",
            "status=pending",
            "consumed(receipt=rcpt-0, effect=eff-0)",
            "[Memory] (1)",
            "name=lab_notes  version=2",
            "[Grants & Monitors] (1 grants, 1 monitors)",
            "grant       notify_grant",
            "monitor     release_feed",
            "[Subruns] (1 direct)",
            "└─ run-child-002 (depth=1",
            "└─ run-grandchild-003 (depth=2",
        ] {
            assert!(
                rendered_1.contains(expected),
                "missing `{expected}` in rendered watch output:\n{rendered_1}"
            );
        }
    }

    #[test]
    fn watch_once_reads_real_store_without_mutating_state() {
        let dir = tempfile::tempdir().unwrap();
        let store_path = dir.path().join("runs.sqlite");
        let mut store = Store::create(&store_path).unwrap();

        let parent_id = "run-live-parent";
        let pin = "sha256:1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef";

        store
            .record_run(
                parent_id,
                &RunHeader {
                    pin_digest: pin.to_string(),
                    bytes: br#"{"workflow":"parent"}"#.to_vec(),
                },
            )
            .unwrap();
        store
            .record_checkpoint(
                parent_id,
                &FrameKey::new("fk1:workflow/step_a").unwrap(),
                br#"{"result":"ok"}"#,
            )
            .unwrap();
        store
            .record_checkpoint(
                parent_id,
                &FrameKey::new("fk1:workflow/grant_notify").unwrap(),
                br#"{"kind":"grant","name":"notify_grant","state":"active"}"#,
            )
            .unwrap();
        store
            .record_checkpoint(
                parent_id,
                &FrameKey::new("fk1:workflow/monitor_feed#poll").unwrap(),
                br#"{"kind":"monitor","name":"release_feed","state":"polling"}"#,
            )
            .unwrap();
        let _ = store
            .reserve_effect(&EffectRequest {
                key: EffectKey {
                    authority_instance_id: "auth-1".to_string(),
                    effect_id: "eff-1".to_string(),
                },
                run_id: parent_id.to_string(),
                frame: FrameKey::new("fk1:workflow/open_pr").unwrap(),
                idempotency_key: "idem-open-pr".to_string(),
                consumer: ConsumerBinding {
                    op_id: "@af/git@1.open_pr".to_string(),
                    args_jcs: br#"{"repo":"org/repo"}"#.to_vec(),
                },
            })
            .unwrap();

        let scope = MemoryScopeKey::for_run(parent_id).unwrap();
        let barrier_frame_1 = FrameKey::new("fk1:workflow/join_1").unwrap();
        store
            .record_checkpoint(
                parent_id,
                &FrameKey::new("fk1:workflow/barrier_fake\n\x1b[2J").unwrap(),
                b"{}",
            )
            .unwrap();
        let barrier_frame_2 = FrameKey::new("fk1:workflow/join_2").unwrap();
        assert_eq!(
            store
                .allocate_barrier_epoch(parent_id, &barrier_frame_1)
                .unwrap(),
            1
        );
        assert_eq!(
            store
                .allocate_barrier_epoch(parent_id, &barrier_frame_2)
                .unwrap(),
            2
        );
        store
            .memory_kv_put(&scope, "lab_notes", b"k1", b"v1")
            .unwrap();

        // An unrelated run referenced by an ordinary effect must NOT appear as a child subrun.
        store
            .record_run(
                "some-other-run",
                &RunHeader {
                    pin_digest: pin.to_string(),
                    bytes: br#"{"workflow":"unrelated"}"#.to_vec(),
                },
            )
            .unwrap();
        let ordinary_eff = EffectRequest {
            key: EffectKey {
                authority_instance_id: "auth-1".to_string(),
                effect_id: "eff-ordinary".to_string(),
            },
            run_id: parent_id.to_string(),
            frame: FrameKey::new("fk1:workflow/ordinary").unwrap(),
            idempotency_key: "idem-ordinary".to_string(),
            consumer: ConsumerBinding {
                op_id: "@af/git@1.open_pr".to_string(),
                args_jcs: br#"{"repo":"org/repo"}"#.to_vec(),
            },
        };
        let _ = store.reserve_effect(&ordinary_eff).unwrap();
        store
            .record_reconciliation(
                &ordinary_eff,
                &afl_engine::storage::EffectState::Completed(
                    br#"{"schema":"afl/subrun@1","child_run_id":"some-other-run"}"#.to_vec(),
                ),
            )
            .unwrap();

        drop(store);

        let (before, status) = load_snapshot(&store_path, parent_id).unwrap();
        let rendered = render_snapshot(&before, status);
        assert!(rendered.contains("\nStatus: running\n"));
        assert!(rendered.contains("Run:    run-live-parent"));
        assert!(rendered.contains("fk1:workflow/step_a"));
        assert!(rendered.contains("@af/git@1.open_pr"));
        assert!(before.grants.is_empty() && before.monitors.is_empty());
        assert!(rendered.contains(
            "\n[Grants & Monitors] (0 grants, 0 monitors)\n  (no typed runtime records)\n"
        ));
        assert!(rendered.contains("name=lab_notes"));
        assert!(rendered.contains("\n[Barriers] (2)\n"));
        assert!(rendered.contains(r"barrier_fake\u{a}\u{1b}[2J"));
        assert!(!rendered.contains('\x1b'));
        assert!(rendered.contains("\n[Subruns] (0 direct)\n"));
        assert!(
            !rendered.contains("some-other-run"),
            "ordinary effect child_run_id must not appear as subrun:\n{rendered}"
        );
        assert!(
            rendered.contains("epoch=1  frame=fk1:workflow/join_1"),
            "missing epoch=1 in watch output:\n{rendered}"
        );
        assert!(
            rendered.contains("epoch=2  frame=fk1:workflow/join_2"),
            "missing epoch=2 in watch output:\n{rendered}"
        );
        assert!(
            !rendered.contains("barrier     $barrier  epoch=0"),
            "allocated barrier epoch must never render as 0:\n{rendered}"
        );

        // Re-reading after watch must yield an identical snapshot (zero mutations).
        let (after, _) = load_snapshot(&store_path, parent_id).unwrap();
        assert_eq!(before, after, "watch must not mutate store state");
    }
}
