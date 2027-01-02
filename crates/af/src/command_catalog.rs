//! The command catalog `af help --json` prints: `af/command-catalog@1` (ADR-0247).
//!
//! The document is generated, never written by hand: every command, argument, default and
//! usage line comes from the clap definition in `cli.rs` as the binary parses it, and the one
//! thing clap cannot say, what a command may do, comes from [`EFFECTS`], one entry per runnable
//! command. A unit test fails when a runnable command has no entry, when an entry names a command
//! that does not exist, and when an entry's condition names a flag its command does not take.

use clap::{ArgAction, Command};
use serde_json::{Value, json};

pub(crate) const SCHEMA: &str = "af/command-catalog@1";

/// Whether a command may spend model tokens.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Tokens {
    /// It never calls a model through AF. A granted host follow-up uses that host's separate
    /// inference authority and limits, not an AF Worker or Task budget.
    Free,
    /// It may dispatch model Workers that charge tokens against a budget; when the condition is
    /// given, only then.
    Charges(When),
}

/// State a command may write, beyond the housekeeping every command shares (ADR-0247).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum State {
    /// A Task Store or a review Campaign's Store: the durable record of a Task or a Campaign.
    Store,
    /// Files outside af's own state: in the repository, a worktree, a branch or a directory or
    /// file the command names.
    Files,
    /// af's machine-local state: the Provider and Project registries and Project Stores,
    /// configuration, installed releases, shell completions and man pages, telemetry and caches.
    Machine,
    /// State off this machine, such as a Remote Check or a cluster artifact replica.
    Remote,
}

/// What a command may need from a person.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Need {
    /// A person completes a Provider's official login, at a private terminal or through the
    /// host's private channel.
    Login,
    /// A developer's signature over an exact decision payload, made outside af.
    Approval,
    /// An interactive terminal: the command opens a screen or an editor.
    Terminal,
}

/// The condition under which an effect applies: `None` always, else the flag as typed (`--apply`)
/// or a short phrase that names one.
pub(crate) type When = Option<&'static str>;

/// What one runnable command may do. An effect is what the command may do, never a promise
/// that it will: a refused command does none of them.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Effects {
    pub(crate) tokens: Tokens,
    pub(crate) writes: &'static [(State, When)],
    pub(crate) human: &'static [(Need, When)],
}

impl State {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Store => "store",
            Self::Files => "files",
            Self::Machine => "machine",
            Self::Remote => "remote",
        }
    }
}

impl Need {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Login => "login",
            Self::Approval => "approval",
            Self::Terminal => "terminal",
        }
    }
}

use Need::{Approval, Login, Terminal};
use State::{Files, Machine, Remote, Store};

/// Reads only: no tokens, no state, no person.
const READS: Effects = Effects {
    tokens: Tokens::Free,
    writes: &[],
    human: &[],
};

const fn writes(writes: &'static [(State, When)]) -> Effects {
    Effects {
        tokens: Tokens::Free,
        writes,
        human: &[],
    }
}

/// A pipeline whose check node lists `remote_checks` pushes its gate branches (ADR-0140).
const REMOTE_CHECKS: When = Some("a pipeline with remote checks");

/// `codex app-server` answers `model/list` against the Provider's `CODEX_HOME` and caches the
/// catalog in `$CODEX_HOME/models_cache.json` (ADR-0146).
const CODEX_MODELS: When = Some("a Codex Provider");

/// The finite wake driver may queue a follow-up in the granted existing Codex session. Native
/// queue/session state is machine-local; any host inference uses the separate follow-up grant.
const CODEX_WAKE: When = Some("an eligible Codex route under its owner follow-up grant");

/// The scheduler advances the receiving Project's journal for an enrolled backlog.
const RECURRING_BACKLOG: When = Some("an enrolled Project backlog");

/// Every runnable command and what it may do, by the command as typed. A runnable command is a
/// visible one without subcommands, or a namespace that also runs on its own (`af`, `af review`,
/// `af storage`).
pub(crate) const EFFECTS: &[(&str, Effects)] = &[
    (
        "af",
        Effects {
            human: &[(Terminal, Some("without a command"))],
            ..READS
        },
    ),
    (
        "af infra",
        writes(&[(Machine, Some("when refreshing the infrastructure cache"))]),
    ),
    ("af infra connect", writes(&[(Machine, None)])),
    (
        "af infra status",
        writes(&[(Machine, Some("when refreshing the infrastructure cache"))]),
    ),
    (
        "af infra allocations",
        writes(&[(Machine, Some("when refreshing the infrastructure cache"))]),
    ),
    (
        "af infra setup",
        Effects {
            human: &[(Approval, Some("exact setup plan ID with --apply"))],
            ..writes(&[
                (
                    Remote,
                    Some("--plan records setup consent in the management journal"),
                ),
                (
                    Remote,
                    Some("--apply records the approved management binding"),
                ),
            ])
        },
    ),
    (
        "af infra plan",
        writes(&[(
            Remote,
            Some("records per-VM and aggregate allocation consent in the management journal"),
        )]),
    ),
    (
        "af infra apply",
        Effects {
            human: &[(Approval, Some("exact allocation or release plan ID"))],
            ..writes(&[
                (
                    Remote,
                    Some("records allocation or release in the management journal"),
                ),
                (
                    Remote,
                    Some("an approved allocation plan can create the declared VMs"),
                ),
                (
                    Remote,
                    Some("an approved release plan can stop the owned VM and retain its disk"),
                ),
            ])
        },
    ),
    (
        "af infra release",
        writes(&[(
            Remote,
            Some("--plan records release consent in the management journal"),
        )]),
    ),
    (
        "af infra host offer",
        writes(&[(
            Remote,
            Some("--plan can record an exact Mac allocation consent"),
        )]),
    ),
    ("af infra inspect", READS),
    ("af infra controller-init", writes(&[(Machine, None)])),
    ("af cluster", READS),
    ("af cluster inbox", READS),
    ("af cluster init", writes(&[(Remote, Some("--apply"))])),
    ("af cluster status", READS),
    ("af cluster enroll", writes(&[(Remote, None)])),
    ("af cluster metadata apply", writes(&[(Remote, None)])),
    ("af cluster metadata snapshot", READS),
    ("af cluster metadata reconcile", READS),
    ("af cluster metadata probe", READS),
    ("af cluster worker advertise", writes(&[(Remote, None)])),
    (
        "af cluster worker run",
        Effects {
            tokens: Tokens::Charges(Some("a compute stage with a model Worker")),
            ..writes(&[(Remote, None)])
        },
    ),
    ("af cluster decision answer", writes(&[(Remote, None)])),
    ("af cluster artifacts publish", writes(&[(Remote, None)])),
    (
        "af cluster artifacts fetch",
        writes(&[(Remote, Some("while pinning the read")), (Files, None)]),
    ),
    (
        "af cluster artifacts admit-work",
        writes(&[(Remote, None), (Files, None)]),
    ),
    (
        "af cluster artifacts admit-gate",
        writes(&[(Remote, None), (Files, None)]),
    ),
    (
        "af cluster artifacts bind-assignment",
        writes(&[(Remote, None)]),
    ),
    ("af cluster artifacts repair", writes(&[(Remote, None)])),
    ("af cluster artifacts release", writes(&[(Remote, None)])),
    ("af cluster artifacts collect", writes(&[(Remote, None)])),
    ("af provider detect", writes(&[(Machine, Some("--apply"))])),
    ("af provider disable", writes(&[(Machine, None)])),
    ("af provider enable", writes(&[(Machine, None)])),
    ("af provider status", READS),
    ("af provider models", writes(&[(Machine, CODEX_MODELS)])),
    (
        "af provider setup",
        Effects {
            human: &[(Login, Some("--login"))],
            ..writes(&[(Machine, None)])
        },
    ),
    ("af provider add", writes(&[(Machine, None)])),
    ("af provider remove", writes(&[(Machine, None)])),
    (
        "af provider auth begin",
        Effects {
            human: &[(Login, None)],
            ..writes(&[(Machine, None)])
        },
    ),
    ("af provider auth status", READS),
    ("af provider auth cancel", writes(&[(Machine, None)])),
    ("af provider recover", writes(&[(Machine, None)])),
    (
        "af provider doctor",
        Effects {
            tokens: Tokens::Charges(None),
            ..writes(&[(Store, None)])
        },
    ),
    (
        "af onboard",
        writes(&[
            (Files, Some("--apply")),
            (Files, Some("--refresh-lock")),
            (Machine, Some("--apply")),
        ]),
    ),
    (
        "af review run",
        Effects {
            tokens: Tokens::Charges(None),
            ..writes(&[(Store, None), (Remote, REMOTE_CHECKS)])
        },
    ),
    ("af review plan", writes(&[(Store, None)])),
    ("af review decide", writes(&[(Store, None)])),
    ("af review decision-context", READS),
    ("af review inspect", READS),
    ("af review show", READS),
    ("af review ledger", READS),
    ("af review report", READS),
    ("af review export", READS),
    (
        "af review resume",
        Effects {
            tokens: Tokens::Charges(None),
            human: &[(Approval, Some("without --execute"))],
            ..writes(&[(Store, None), (Remote, REMOTE_CHECKS)])
        },
    ),
    (
        "af review continue",
        Effects {
            tokens: Tokens::Charges(Some("--execute")),
            ..writes(&[
                (Store, None),
                (Remote, Some("--execute, a pipeline with remote checks")),
            ])
        },
    ),
    (
        "af task start",
        Effects {
            tokens: Tokens::Charges(Some("--execute")),
            ..writes(&[
                (Store, None),
                (
                    Remote,
                    Some("--execute, a pipeline with remote checks or captured cluster inputs"),
                ),
            ])
        },
    ),
    // Placement eligibility reads the captured selector and pinned fleet inventory.
    ("af task eligibility", READS),
    ("af task plan", writes(&[(Store, None)])),
    ("af task refresh", writes(&[(Store, None)])),
    ("af task decision-payload", writes(&[(Files, None)])),
    ("af task output", writes(&[(Files, Some("--output"))])),
    (
        "af task approve",
        Effects {
            human: &[(Approval, None)],
            ..writes(&[(Store, None)])
        },
    ),
    (
        "af task reject",
        Effects {
            human: &[(Approval, None)],
            ..writes(&[(Store, None)])
        },
    ),
    (
        "af task run",
        Effects {
            tokens: Tokens::Charges(None),
            ..writes(&[
                (Store, None),
                (
                    Remote,
                    Some("a pipeline with remote checks, cluster inputs, or cluster placement"),
                ),
            ])
        },
    ),
    ("af task wait", READS),
    ("af task status", READS),
    ("af task events", READS),
    ("af task cancel", writes(&[(Store, None)])),
    ("af task wake capabilities", READS),
    // The grant records a route in the Task Store, creates the private capability file and
    // binds the original session in the independent machine control Store.
    (
        "af task wake grant",
        writes(&[(Store, None), (Files, None), (Machine, None)]),
    ),
    ("af task wake register", writes(&[(Store, None)])),
    ("af task wake inspect", READS),
    ("af task wake revoke", writes(&[(Store, None)])),
    (
        "af task wake drain",
        writes(&[(Store, None), (Machine, CODEX_WAKE)]),
    ),
    // Pulling also reconciles history, accepts a packet and commits native intent. The Pi
    // extension, outside this command, invokes the separately granted native follow-up.
    ("af task wake pi-next", writes(&[(Store, None)])),
    ("af scenario roadmap validate", READS),
    (
        "af scenario roadmap create",
        Effects {
            human: &[(Approval, Some("exact revision confirmation"))],
            ..writes(&[(Store, None)])
        },
    ),
    (
        "af scenario roadmap revise",
        Effects {
            human: &[(Approval, Some("exact revision confirmation"))],
            ..writes(&[(Store, None)])
        },
    ),
    ("af scenario roadmap show", READS),
    ("af scenario roadmap list", READS),
    ("af scenario validate", READS),
    ("af scenario template-pin", writes(&[(Store, None)])),
    ("af scenario prepare", writes(&[(Store, None)])),
    ("af scenario evidence-source", READS),
    ("af scenario performance-proof", READS),
    ("af scenario implementation-proof", READS),
    ("af scenario experiment-source", writes(&[(Files, None)])),
    ("af scenario candidate-source", writes(&[(Files, None)])),
    (
        "af scenario start",
        Effects {
            tokens: Tokens::Charges(Some("--execute")),
            writes: &[
                (Store, None),
                (Files, Some("authorized file action")),
                (Remote, Some("--context or authorized publication adapter")),
            ],
            human: &[(Approval, Some("exact pin confirmation"))],
        },
    ),
    ("af scenario show", READS),
    ("af scenario output", writes(&[(Files, Some("--output"))])),
    ("af scenario list", READS),
    (
        "af scenario resume",
        Effects {
            tokens: Tokens::Charges(None),
            writes: &[
                (Store, None),
                (Files, Some("authorized file action")),
                (Remote, Some("--context or authorized publication adapter")),
            ],
            human: &[],
        },
    ),
    (
        "af scenario drive",
        Effects {
            tokens: Tokens::Charges(None),
            writes: &[
                (Store, None),
                (Files, Some("authorized file action")),
                (Remote, Some("authorized publication adapter")),
            ],
            human: &[],
        },
    ),
    ("af scenario driver-status", READS),
    (
        "af scenario cancel",
        writes(&[(Store, None), (Remote, Some("--context"))]),
    ),
    ("af scenario decision-payload", writes(&[(Files, None)])),
    (
        "af scenario decide",
        Effects {
            human: &[(Approval, None)],
            ..writes(&[(Store, None)])
        },
    ),
    ("af ant validate", READS),
    ("af ant add", writes(&[(Store, None)])),
    ("af ant show", READS),
    ("af ant output", writes(&[(Files, Some("--output"))])),
    ("af ant backlog validate", writes(&[(Store, None)])),
    (
        "af ant backlog enroll",
        Effects {
            human: &[(
                Approval,
                Some("exact revision confirmation with --confirm-pin"),
            )],
            ..writes(&[(Store, None), (Machine, None)])
        },
    ),
    ("af ant backlog show", READS),
    ("af ant backlog pause", writes(&[(Machine, None)])),
    ("af ant backlog resume", writes(&[(Machine, None)])),
    ("af ant scheduler status", READS),
    ("af ant scheduler stop", writes(&[(Store, None)])),
    (
        "af ant scheduler run",
        Effects {
            tokens: Tokens::Charges(None),
            writes: &[
                (Store, None),
                (Machine, RECURRING_BACKLOG),
                (Files, Some("authorized file action")),
                (Remote, Some("authorized publication adapter")),
            ],
            human: &[],
        },
    ),
    ("af ant list", READS),
    ("af ant enable", writes(&[(Store, None)])),
    ("af ant pause", writes(&[(Store, None)])),
    ("af ant disable", writes(&[(Store, None)])),
    ("af ant cancel-active", writes(&[(Remote, None)])),
    (
        "af ant tick",
        Effects {
            tokens: Tokens::Charges(None),
            writes: &[
                (Store, None),
                (Machine, RECURRING_BACKLOG),
                (Files, Some("authorized file action")),
                (Remote, Some("authorized publication adapter")),
            ],
            human: &[],
        },
    ),
    ("af task findings", READS),
    ("af task materialize", writes(&[(Files, None)])),
    ("af task diff", READS),
    ("af task explain", READS),
    ("af task export", writes(&[(Files, None)])),
    ("af task deliver", writes(&[(Files, None), (Store, None)])),
    ("af task observe-adoption", writes(&[(Store, None)])),
    ("af task list", READS),
    ("af task gc", writes(&[(Store, Some("--apply"))])),
    ("af task show", READS),
    ("af task report", READS),
    ("af self status", writes(&[(Machine, Some("--refresh"))])),
    (
        "af self update",
        writes(&[(Machine, Some("without --check"))]),
    ),
    (
        "af self channel",
        writes(&[(Machine, Some("with a channel"))]),
    ),
    ("af self rollback", writes(&[(Machine, None)])),
    ("af self install", writes(&[(Machine, None)])),
    ("af self remove", writes(&[(Machine, None)])),
    ("af self prune", writes(&[(Machine, None)])),
    (
        "af self setup-shell",
        writes(&[(Machine, Some("--write")), (Machine, Some("--remove"))]),
    ),
    (
        "af self uninstall",
        writes(&[(Machine, None), (Store, Some("--purge"))]),
    ),
    (
        "af self optimize",
        Effects {
            tokens: Tokens::Charges(Some("--execute")),
            ..writes(&[(Store, None)])
        },
    ),
    ("af doctor", READS),
    ("af help", READS),
    ("af schema show", READS),
    (
        "af lang open-pr",
        Effects {
            tokens: Tokens::Free,
            writes: &[(Store, None), (Remote, None)],
            human: &[(Approval, None)],
        },
    ),
    (
        "af lang merge",
        Effects {
            tokens: Tokens::Free,
            writes: &[(Store, None), (Remote, None)],
            human: &[(Approval, None)],
        },
    ),
    ("af lang run-report attach", READS),
    ("af lang run-report preimage", READS),
    ("af lang run-report verify", READS),
    ("af lang execution verify", READS),
    ("af lang execution export", writes(&[(Files, None)])),
    // The offline AFL commands dispatch before AF's self-management and Store setup.
    ("af lang init", writes(&[(Files, None)])),
    ("af lang pkg lock", writes(&[(Files, None)])),
    ("af lang validate", READS),
    ("af lang check", READS),
    ("af lang compile", READS),
    ("af lang test", READS),
    ("af lang dev", READS),
    ("af lang explain", READS),
    ("af lang help", READS),
    ("af lang pkg add", READS),
    ("af lang pkg export", READS),
    ("af lang pkg mirror", READS),
    ("af lang pkg import", READS),
    ("af lang trust-dev-init", writes(&[(Files, None)])),
    ("af lang trust-preimage", READS),
    ("af lang auth-challenge", writes(&[(Store, None)])),
    ("af lang pin", writes(&[(Store, None)])),
    (
        "af lang start",
        Effects {
            tokens: Tokens::Charges(None),
            writes: &[(Store, None)],
            human: &[],
        },
    ),
    ("af lang status", READS),
    ("af lang wait", READS),
    ("af lang watch", READS),
    ("af lang decide", writes(&[(Store, Some("--choice"))])),
    ("af lang resume", writes(&[(Store, None)])),
    ("af lang artifact list", READS),
    (
        "af lang artifact export",
        writes(&[(Files, Some("--out path other than -"))]),
    ),
    ("af lang restart", writes(&[(Store, None)])),
    ("af lang worker", writes(&[(Files, None)])),
    (
        "af lang run",
        Effects {
            tokens: Tokens::Charges(None),
            writes: &[(Store, None), (Machine, None), (Files, Some("--out"))],
            human: &[(Terminal, Some("--approve-once"))],
        },
    ),
    ("af lang trace", READS),
    ("af lang provider-info", READS),
    ("af lang doctor", READS),
    ("af auth grant", writes(&[(Machine, None)])),
    ("af auth yolo", writes(&[(Machine, None)])),
    ("af auth status", READS),
    ("af auth revoke", writes(&[(Machine, None)])),
    ("af auth request", READS),
    ("af worker enroll-provider", writes(&[(Machine, None)])),
    ("af worker status", READS),
    (
        "af fleet run",
        Effects {
            tokens: Tokens::Charges(None),
            writes: &[
                (Store, None),
                (Machine, None),
                (Remote, None),
                (Files, Some("--out")),
            ],
            human: &[(Terminal, Some("--approve-once"))],
        },
    ),
    ("af project show", READS),
    ("af report record", writes(&[(Machine, None)])),
    ("af report collection-scenario", READS),
    ("af report collection accept", writes(&[(Machine, None)])),
    ("af report collection ack", writes(&[(Machine, None)])),
    ("af report collection analyze", writes(&[(Machine, None)])),
    ("af report collection export", READS),
    ("af report collection freeze", writes(&[(Machine, None)])),
    ("af report collection outbox", READS),
    // A new Run may import and acknowledge Reports and record its Action receipt.
    ("af report collection run", writes(&[(Machine, None)])),
    ("af report collection show", READS),
    ("af report collection withdraw", writes(&[(Machine, None)])),
    ("af backlog accept", writes(&[(Machine, None)])),
    ("af backlog ack", writes(&[(Machine, None)])),
    ("af backlog batch audit", READS),
    ("af backlog batch close", writes(&[(Machine, None)])),
    ("af backlog batch reconsider", writes(&[(Machine, None)])),
    ("af backlog batch settle", writes(&[(Machine, None)])),
    ("af backlog batch tick", writes(&[(Machine, None)])),
    ("af backlog export", READS),
    ("af backlog outbox", READS),
    ("af backlog record", writes(&[(Machine, None)])),
    ("af backlog inbox", READS),
    ("af backlog list", READS),
    ("af backlog show", READS),
    ("af project workspaces", READS),
    ("af project survey", READS),
    ("af project refresh", writes(&[(Machine, None)])),
    ("af project history", READS),
    (
        "af project workspace new",
        writes(&[(Files, None), (Machine, None)]),
    ),
    ("af project workspace add", writes(&[(Machine, None)])),
    (
        "af project workspace remove",
        writes(&[(Machine, None), (Files, Some("--delete-worktree"))]),
    ),
    ("af project brief", READS),
    ("af setup agents", writes(&[(Files, Some("--write"))])),
    ("af catalog init", writes(&[(Files, None)])),
    ("af catalog test", READS),
    ("af catalog digest", READS),
    ("af catalog sync", writes(&[(Files, None)])),
    ("af config show", READS),
    (
        "af config edit",
        Effects {
            human: &[(Terminal, None)],
            ..writes(&[
                (Machine, Some("--layer user")),
                (Files, Some("--layer directory, project or local")),
            ])
        },
    ),
    ("af config paths", READS),
    ("af storage", READS),
    (
        "af storage prune",
        writes(&[(Machine, Some("--apply")), (Store, Some("--apply"))]),
    ),
    ("af telemetry status", READS),
    ("af telemetry reindex", writes(&[(Machine, None)])),
    ("af telemetry runs", READS),
    ("af telemetry show", READS),
    ("af telemetry turns", READS),
    ("af telemetry tools", READS),
    ("af telemetry context", READS),
    ("af telemetry reasoning", READS),
    ("af telemetry search", READS),
    ("af telemetry config", READS),
    ("af telemetry tail", READS),
    ("af telemetry ledger", READS),
    ("af telemetry gc", writes(&[(Machine, Some("--apply"))])),
    ("af completions", READS),
];

/// The command tree as the binary parses it, global arguments propagated.
fn tree() -> Command {
    use clap::CommandFactory as _;
    let mut root = crate::cli::Af::command();
    root.build();
    root
}

/// The visible subcommands of `command`.
fn visible(command: &Command) -> impl Iterator<Item = &Command> {
    command
        .get_subcommands()
        .filter(|subcommand| !subcommand.is_hide_set())
}

/// The arguments of `command` a person can type: not hidden, not `--help`.
fn arguments(command: &Command) -> impl Iterator<Item = &clap::Arg> {
    command.get_arguments().filter(|argument| {
        !argument.is_hide_set()
            && !matches!(
                argument.get_action(),
                ArgAction::Help | ArgAction::HelpShort | ArgAction::HelpLong | ArgAction::Version
            )
    })
}

/// A visible command without subcommands, or a namespace that takes arguments of its own and
/// does not require a subcommand.
fn runnable(command: &Command) -> bool {
    visible(command).next().is_none()
        || (!command.is_subcommand_required_set() && arguments(command).next().is_some())
}

/// Every visible command below and including `command`, depth first in definition order, each
/// with its words after `af`.
fn walk<'a>(command: &'a Command, path: Vec<String>, into: &mut Vec<(Vec<String>, &'a Command)>) {
    into.push((path.clone(), command));
    for subcommand in visible(command) {
        let mut child = path.clone();
        child.push(subcommand.get_name().to_owned());
        walk(subcommand, child, into);
    }
}

fn typed(path: &[String]) -> String {
    std::iter::once("af")
        .chain(path.iter().map(String::as_str))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Everything wrong between a command tree and an effects table: a runnable command without an
/// entry, an entry that names no runnable command or is listed twice, and a condition naming a
/// flag its command does not take.
#[cfg(test)]
fn problems(root: &Command, table: &[(&str, Effects)]) -> Vec<String> {
    let mut commands = Vec::new();
    walk(root, Vec::new(), &mut commands);
    let mut problems = Vec::new();
    for (path, command) in &commands {
        let name = typed(path);
        if runnable(command) && !table.iter().any(|(entry, _)| *entry == name) {
            problems.push(format!("{name}: runnable, without an effects entry"));
        }
    }
    for (index, (entry, effects)) in table.iter().enumerate() {
        if table[..index].iter().any(|(earlier, _)| earlier == entry) {
            problems.push(format!("{entry}: listed twice"));
        }
        let Some((_, command)) = commands
            .iter()
            .find(|(path, command)| typed(path) == *entry && runnable(command))
        else {
            problems.push(format!("{entry}: an effects entry for no runnable command"));
            continue;
        };
        let longs: Vec<String> = arguments(command)
            .filter_map(|argument| argument.get_long().map(|long| format!("--{long}")))
            .collect();
        let charges = match effects.tokens {
            Tokens::Charges(when) => vec![when],
            Tokens::Free => Vec::new(),
        };
        let conditions = charges
            .into_iter()
            .chain(effects.writes.iter().map(|(_, when)| *when))
            .chain(effects.human.iter().map(|(_, when)| *when))
            .flatten();
        for condition in conditions {
            for flag in condition
                .split([' ', ','])
                .filter(|word| word.starts_with("--"))
            {
                if !longs.iter().any(|long| long == flag) {
                    problems.push(format!("{entry}: `{condition}` names {flag}, not its flag"));
                }
            }
        }
    }
    problems
}

fn when(condition: When) -> Value {
    condition.map_or(Value::Null, |condition| json!(condition))
}

fn effects_json(effects: &Effects) -> Value {
    let (tokens, charges_when) = match effects.tokens {
        Tokens::Free => ("free", Value::Null),
        Tokens::Charges(condition) => ("charges", when(condition)),
    };
    json!({
        "tokens": tokens,
        "charges_when": charges_when,
        "writes": effects.writes.iter().map(|(state, condition)| json!({
            "state": state.as_str(),
            "when": when(*condition),
        })).collect::<Vec<_>>(),
        "human": effects.human.iter().map(|(need, condition)| json!({
            "need": need.as_str(),
            "when": when(*condition),
        })).collect::<Vec<_>>(),
    })
}

fn text(styled: Option<&clap::builder::StyledStr>) -> Value {
    styled.map_or(Value::Null, |styled| json!(styled.to_string().trim()))
}

fn argument_json(argument: &clap::Arg) -> Value {
    // A flag has no value: clap's own placeholder and `false` default for it are not shown.
    let takes_value = argument.get_action().takes_values();
    let value_names: Vec<String> = match argument.get_value_names() {
        _ if !takes_value => Vec::new(),
        Some(names) => names.iter().map(ToString::to_string).collect(),
        None => vec![argument.get_id().as_str().to_uppercase()],
    };
    let default: Vec<String> = if takes_value {
        argument
            .get_default_values()
            .iter()
            .map(|value| value.to_string_lossy().into_owned())
            .collect()
    } else {
        Vec::new()
    };
    let possible: Vec<String> = argument
        .get_possible_values()
        .iter()
        .filter(|value| !value.is_hide_set())
        .map(|value| value.get_name().to_owned())
        .collect();
    json!({
        "name": argument.get_id().as_str(),
        "long": argument.get_long().map(|long| format!("--{long}")),
        "short": argument.get_short().map(|short| format!("-{short}")),
        "positional": argument.is_positional(),
        "value_names": value_names,
        "takes_value": takes_value,
        "repeatable": matches!(argument.get_action(), ArgAction::Append | ArgAction::Count),
        "required": argument.is_required_set(),
        "global": argument.is_global_set(),
        "default": default,
        "possible_values": possible,
        "env": argument.get_env().map(|env| env.to_string_lossy().into_owned()),
        "heading": argument.get_help_heading(),
        "help": text(argument.get_help().or_else(|| argument.get_long_help())),
    })
}

fn command_json(path: &[String], command: &Command) -> Value {
    let name = typed(path);
    let usage = command.clone().render_usage().to_string();
    let usage: Vec<&str> = usage
        .trim()
        .trim_start_matches("Usage:")
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    let effects = runnable(command).then(|| {
        let (_, effects) = EFFECTS
            .iter()
            .find(|(entry, _)| *entry == name)
            .unwrap_or_else(|| panic!("{name} has no effects entry (command_catalog tests)"));
        effects_json(effects)
    });
    json!({
        "command": name,
        "path": path,
        "about": text(command.get_about()),
        "aliases": command.get_visible_aliases().collect::<Vec<_>>(),
        "usage": usage,
        "runnable": runnable(command),
        "subcommands": visible(command).map(Command::get_name).collect::<Vec<_>>(),
        "arguments": arguments(command).map(argument_json).collect::<Vec<_>>(),
        "effects": effects,
    })
}

/// `af help [COMMAND...] --json`: the catalog of the command `words` names, as typed (an alias
/// is the command it names), and every visible command below it; the whole tree without words.
/// A word that names no visible command is refused with the sentence `af help` prints.
pub(crate) fn document(words: &[String]) -> Result<Value, String> {
    let root = tree();
    let mut command = &root;
    let mut path = Vec::new();
    for word in words {
        match visible(command).find(|subcommand| {
            subcommand.get_name() == word || subcommand.get_all_aliases().any(|alias| alias == word)
        }) {
            Some(subcommand) => {
                path.push(subcommand.get_name().to_owned());
                command = subcommand;
            }
            None => {
                return Err(format!(
                    "no command {}; run af help --json for every command",
                    crate::terminal_text(&typed(words))
                ));
            }
        }
    }
    let mut commands = Vec::new();
    walk(command, path.clone(), &mut commands);
    Ok(json!({
        "schema": SCHEMA,
        "af_version": env!("CARGO_PKG_VERSION"),
        "scope": typed(&path),
        "commands": commands
            .iter()
            .map(|(path, command)| command_json(path, command))
            .collect::<Vec<_>>(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_runnable_command_has_one_effects_entry_and_every_entry_names_one() {
        assert_eq!(problems(&tree(), EFFECTS), Vec::<String>::new());
    }

    /// The check above is not vacuous: a command missing from the table, an entry for a command
    /// that does not exist and a condition with a flag the command does not take each fail it.
    #[test]
    fn a_missing_entry_an_unknown_command_and_an_unknown_flag_are_problems() {
        let without: Vec<(&str, Effects)> = EFFECTS
            .iter()
            .copied()
            .filter(|(entry, _)| *entry != "af task run")
            .collect();
        assert_eq!(
            problems(&tree(), &without),
            ["af task run: runnable, without an effects entry"]
        );
        let mut extra = EFFECTS.to_vec();
        extra.push(("af task nope", READS));
        extra.push(("af task", READS));
        extra.push(("af doctor", writes(&[(Files, Some("--apply"))])));
        assert_eq!(
            problems(&tree(), &extra),
            [
                "af task nope: an effects entry for no runnable command",
                "af task: an effects entry for no runnable command",
                "af doctor: listed twice",
                "af doctor: `--apply` names --apply, not its flag",
            ]
        );
    }

    #[test]
    fn the_catalog_is_generated_from_the_command_tree() {
        let document = document(&[]).unwrap();
        assert_eq!(document["schema"], SCHEMA);
        assert_eq!(document["scope"], "af");
        let commands = document["commands"].as_array().unwrap();
        let mut walked = Vec::new();
        let root = tree();
        walk(&root, Vec::new(), &mut walked);
        assert_eq!(commands.len(), walked.len());
        let runnable = commands
            .iter()
            .filter(|command| command["runnable"] == true)
            .count();
        assert_eq!(runnable, EFFECTS.len());
        for command in commands {
            assert_eq!(
                command["runnable"] == true,
                !command["effects"].is_null(),
                "{command}"
            );
        }
        let run = commands
            .iter()
            .find(|command| command["command"] == "af task run")
            .unwrap();
        assert_eq!(run["path"], json!(["task", "run"]));
        assert_eq!(run["effects"]["tokens"], "charges");
        let confirm = run["arguments"]
            .as_array()
            .unwrap()
            .iter()
            .find(|argument| argument["long"] == "--confirm-plan")
            .unwrap();
        assert_eq!(confirm["takes_value"], true);
        assert_eq!(confirm["value_names"], json!(["PLAN_ID"]));
        let metadata_apply = commands
            .iter()
            .find(|command| command["command"] == "af cluster metadata apply")
            .unwrap();
        assert!(
            metadata_apply["about"]
                .as_str()
                .unwrap()
                .contains("Mac epochs require live guest proof")
        );
        let hidden = commands
            .iter()
            .any(|command| command["command"] == "af self man");
        assert!(!hidden, "a hidden command is not in the catalog");
    }

    #[test]
    fn performance_proof_is_read_only_and_describes_its_required_inputs() {
        let document = document(&["scenario".into(), "performance-proof".into()]).unwrap();
        assert_eq!(document["scope"], "af scenario performance-proof");
        let commands = document["commands"].as_array().unwrap();
        assert_eq!(commands.len(), 1);
        let proof = &commands[0];
        assert_eq!(proof["runnable"], true);
        assert_eq!(
            proof["effects"],
            json!({"tokens": "free", "charges_when": null, "writes": [], "human": []})
        );
        for flag in ["--file", "--repo", "--task-state"] {
            let argument = proof["arguments"]
                .as_array()
                .unwrap()
                .iter()
                .find(|argument| argument["long"] == flag)
                .unwrap();
            assert_eq!(argument["required"], true, "{flag}");
            assert_eq!(argument["takes_value"], true, "{flag}");
            assert!(
                argument["help"]
                    .as_str()
                    .is_some_and(|help| !help.is_empty()),
                "{flag}"
            );
        }
    }

    #[test]
    fn scenario_driver_effects_match_resume_and_status_is_read_only() {
        let effects = |command: &str| {
            document(&["scenario".into(), command.into()]).unwrap()["commands"][0]["effects"]
                .clone()
        };
        for (command, remote_when) in [
            ("drive", "authorized publication adapter"),
            ("resume", "--context or authorized publication adapter"),
        ] {
            assert_eq!(
                effects(command),
                json!({
                    "tokens": "charges", "charges_when": null, "human": [],
                    "writes": [
                        {"state": "store", "when": null},
                        {"state": "files", "when": "authorized file action"},
                        {"state": "remote", "when": remote_when},
                    ],
                }),
                "{command}"
            );
        }
        for command in ["driver-status", "show"] {
            assert_eq!(
                effects(command),
                json!({"tokens": "free", "charges_when": null, "writes": [], "human": []}),
                "{command}"
            );
        }
    }

    #[test]
    fn ant_cancel_active_only_writes_cluster_state() {
        let document = document(&["ant".into(), "cancel-active".into()]).unwrap();
        assert_eq!(
            document["commands"][0]["effects"],
            json!({
                "tokens": "free",
                "charges_when": null,
                "writes": [{"state": "remote", "when": null}],
                "human": [],
            })
        );
    }

    /// The `writes` of one command as the catalog prints them: `(state, when)` pairs.
    fn printed_writes(command: &str) -> Vec<(String, Value)> {
        let document = document(&[]).unwrap();
        let entry = document["commands"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["command"] == command)
            .unwrap_or_else(|| panic!("{command} is in the catalog"))
            .clone();
        entry["effects"]["writes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|write| {
                (
                    write["state"].as_str().unwrap().to_owned(),
                    write["when"].clone(),
                )
            })
            .collect()
    }

    /// For a Codex Provider, `af provider models` starts `codex app-server`, which caches the
    /// catalog in the Provider's `$CODEX_HOME/models_cache.json`: machine-local state.
    #[test]
    fn provider_models_writes_machine_state_for_a_codex_provider() {
        assert_eq!(
            printed_writes("af provider models"),
            [("machine".to_owned(), json!("a Codex Provider"))]
        );
    }

    /// `af review plan --file` opens a Task and records its proposed plan without an Attempt.
    #[test]
    fn review_plan_always_records_its_native_task_plan() {
        assert_eq!(
            printed_writes("af review plan"),
            [("store".to_owned(), Value::Null)]
        );
    }

    /// `af review run --file` executes a Review Task whose pipeline's
    /// remote checks may push gate branches and a draft gate pull request (ADR-0140).
    #[test]
    fn review_run_with_file_and_remote_checks_writes_remote_state() {
        for command in ["af review run", "af review resume"] {
            assert_eq!(
                printed_writes(command),
                [
                    ("store".to_owned(), Value::Null),
                    ("remote".to_owned(), json!("a pipeline with remote checks")),
                ],
                "{command}"
            );
        }
    }

    /// Delivery writes the delivered files and persists its preparation and terminal delivery
    /// records in the Task Store (ADR-0031).
    #[test]
    fn task_deliver_writes_files_and_the_store() {
        assert_eq!(
            printed_writes("af task deliver"),
            [
                ("files".to_owned(), Value::Null),
                ("store".to_owned(), Value::Null),
            ]
        );
    }

    #[test]
    fn wake_effects_distinguish_reads_journal_writes_and_granted_host_queueing() {
        let document = document(&["task".into(), "wake".into()]).unwrap();
        let commands = document["commands"].as_array().unwrap();
        assert_eq!(commands.len(), 8); // namespace plus seven runnable commands
        for (name, expected_writes) in [
            ("capabilities", json!([])),
            (
                "grant",
                json!([
                    {"state": "store", "when": null},
                    {"state": "files", "when": null},
                    {"state": "machine", "when": null}
                ]),
            ),
            ("register", json!([{"state": "store", "when": null}])),
            ("inspect", json!([])),
            ("revoke", json!([{"state": "store", "when": null}])),
            (
                "drain",
                json!([
                    {"state": "store", "when": null},
                    {"state": "machine", "when": "an eligible Codex route under its owner follow-up grant"}
                ]),
            ),
            ("pi-next", json!([{"state": "store", "when": null}])),
        ] {
            let command = commands
                .iter()
                .find(|entry| entry["command"] == format!("af task wake {name}"))
                .unwrap();
            assert_eq!(command["runnable"], true, "{name}");
            assert_eq!(
                command["effects"],
                json!({"tokens": "free", "charges_when": null, "writes": expected_writes, "human": []}),
                "{name}"
            );
        }
    }

    #[test]
    fn task_cluster_context_selectors_preserve_the_existing_command_effects() {
        for verb in ["plan", "run", "show"] {
            let catalog = document(&["task".into(), verb.into()]).unwrap();
            let command = &catalog["commands"][0];
            assert_eq!(command["command"], format!("af task {verb}"));
            assert!(
                command["arguments"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|argument| { argument["long"] == "--context" })
            );
            assert_eq!(
                command["arguments"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|argument| argument["long"] == "--require-host"),
                verb == "plan"
            );
        }
        assert_eq!(
            printed_writes("af task plan"),
            [("store".into(), Value::Null)]
        );
        assert!(printed_writes("af task show").is_empty());
    }
}
