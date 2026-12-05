# Driving af from an agent

## Repository entry point

`af help agents --snippet` prints the following block for `AGENTS.md`. Preview its installation
with `af setup agents`; `af setup agents --write` installs the block and the two af skills.

<!-- af-agent-snippet:start -->
<!-- af-agent-help:start -->
For work with af in this repository, run `af help agents` first: it is the whole loop
(plan, run, status, findings, diff, deliver, report).
Add `--json` to each command: it then prints one versioned document.
Branch on `state.outcome` and run `state.next_action`; never guess a next command.
Never add `--login` in an agent session: a login is the person's and is done privately.
<!-- af-agent-help:end -->
<!-- af-agent-snippet:end -->

## Replace your scripts

| Script pattern | af command or setting |
|---|---|
| Read CAS findings | `af task findings TASK_ID --json` |
| Write a candidate | `af task materialize TASK_ID --into DIR` |
| Parse check failures | `af task show TASK_ID --checks --json` |
| Scrape a plan ID | `af task plan --file TASK_FILE --json` |
| Paste findings into a goal | `af task run NEW --from OLD` |
| Build a PR body | `af task report TASK_ID --pr-body` |
| Check disk before launch | `[storage] min_free_bytes` |
| Retry a failed Gate | `af task run TASK_ID --retry-gate` |
| Find the Tasks that need you | `af task list --attention --json` |
| Poll a running Task in a loop | `af task events TASK_ID` |

The findings command reads a recorded review round; an absent round appears in state.
Materialize requires a clean Git worktree unless `--force`; add `--allow-unverified` for an
unverified candidate or `--snapshot ID` for another recorded Snapshot. Show reads recorded checks,
including failures, without rerunning them. Plan is token-free; read `.plan_id` from its JSON.
Continuation uses OLD's reviewed candidate and recorded findings, then requires confirmation of
the exact new plan. The PR body requires the repository template and a valid lines block; failure
prints no partial body. The machine's free-disk floor refuses work before spend. Gate retry needs
an eligible failed check on the same sealed candidate and remains bound by approval, deadline and
budgets; it does not decide that a failure was flaky. The attention list groups every Task of
the Store by what it waits for and names each one's next command. The event stream prints each
event the Store records as one JSON line and ends with one terminal record; `--after N` resumes
it.

This is the loop a coding agent, or a script, runs to get a change made through af: plan a
Task, run it, read how it ended, read its findings, look at its change, run another round
when it needs one, deliver it, and describe it in a pull request. Every step is one `af task`
command; with `--json` each prints exactly one versioned document on stdout, and progress and
the last line go to stderr (`af help json`). `af help agents` prints this page.

A Task is one bounded unit of work: a goal, its limits, and the Pipeline that does it. A
Worker is a program a Pipeline node runs (a model CLI or a command), and each try of one is an
Attempt. A Snapshot is an exact tree of files the Task recorded: its source, and the candidate
its implementer produced. The Store is the directory that keeps all of it (`--state`, or a
default per checkout). `af help task-states` lists every state a Task can be in.

Start at step 1, with no readiness check first. A refusal under `--json` names its fix in
`next_action` when one command can fix it; `af provider status`, `af provider detect`,
`af doctor` and `af onboard` are for when a refusal points there or the person asks. Read the
references when a document, an exit code, a Task file, a state or a refusal needs them, not as
steps before work: `af help json`, `af help exit-codes`, `af help task-file`,
`af help task-states` and `af help errors CAUSE`.

A standalone Review is also a Task: `af review plan --file ../review.json --json` captures its
native plan without an Attempt. Supply committed Task catalog authority; `af onboard` emits a
standalone example to copy outside the checkout. Select authority and reviewed source independently
with `--authority`, `--base` and `--candidate` or `--uncommitted`. Inspect the exact recorded plan,
then run `af review resume TASK_ID --confirm-plan PLAN_ID`. Provider bindings use the catalog's
aliases and the common `--bindings` file. Retired Campaign selectors/configuration are refused.

## Running af from inside an agent

An agent's host sandbox may deny a CLI probe, such as `codex app-server` before it answers
`initialize`. `af provider status --json` and `af provider detect --json` then report
`probe_denied` and exit 8: compatibility and login remain unknown. Tell the user to run af outside
that sandbox or approve the needed host permission, then retry the command. Reinstalling the CLI
does not grant a sandbox permission. `af doctor` shows the detected harness, sandbox and network
context; these markers explain the environment but never prove that a Provider CLI is compatible.

## Capture a defect or gap

From the Project checkout, immediately record the observed fact with
`af backlog record --report-id ID --title TITLE --observed FACT --json`. Choose a unique
producer ID before capture. Attach private evidence with `--evidence-file`. If you lose
the receipt, repeat the identical command from the same Workspace and source revision.
Continue the current Task after local capture. In an isolated Worker tree, give the
supervising developer the fact and bounded private evidence to record in the Project
checkout. Classification, duplicate decisions and ticket publication happen separately.
[Project backlog runbook](project-backlog.md)

## Learning the commands

`af help --json` prints every command as one `af/command-catalog@1` document, generated from
the command definitions the binary parses: its usage, subcommands and arguments, and for each
runnable command its `effects`: whether it may charge tokens (`tokens`, `charges_when`), the
state it may write (`store`, `files`, `machine`, `remote`) and what it needs from a person
(`login`, `approval`, `terminal`), each with the flag that turns it on. `af help task run --json`
prints one command. A command this page describes, or one a `next_action` names, needs no such
lookup first. Before you run any other command for the first time, read its `effects`: one with
`tokens` `free`, no `writes` and no `human` only reads. Every page is a document too:
`af help agents --json` prints this page as one `af/help-topic@1` document whose `text` is the
page `af help agents` prints below its title line, and so does every other topic and
`af help errors CAUSE` with `--json` added; a word that is also a command, such as `config`,
prints the command's catalog. `af schema show ID` prints the schema of any document
`af help json` names, and `af schema show` lists the IDs.

## 1. Plan

`af task plan --file TASK_FILE --json` captures the Task file and the checkout and compiles the
plan without running anything: one `af/task-inspection@25` document whose `plan_id` is the
plan to confirm and whose `state.next_action` is the command that runs it. A plan that does
not fit its limits is refused with `af/task-selection@3`, whose `next_action` is the `--fit`
command that plans with the smallest limits that fit.

## 2. Run, or run in the background

`af task run TASK_ID --confirm-plan PLAN_ID --json` runs exactly that plan and prints the
finished Task as `af/task-inspection@25`. While it waits it prints on stderr one line per node
that starts or finishes, with the time since the run started and the tokens charged so far
(`af task run: implement finished (2 min elapsed, 41k tokens so far)`), and every 5 minutes a
heartbeat (`af task run: implement running 23 min, 412k tokens, host load 11.2`); `--quiet`
keeps them back.

An agent that must not hold a terminal for the whole run detaches it:
`af task run TASK_ID --confirm-plan PLAN_ID --detach --json` returns once the run holds the
Task, with one `af/task-detached@4` document naming its pid, its host and its log, a file under
the Store's `runs/` directory, and `admitted: true`. A run not admitted within 2 minutes is not
claimed to run: exit 4, `admitted: false` and `next_action` `af task status TASK_ID`. The run
survives the shell that started it. Then
`af task wait TASK_ID --json` blocks until the Task settles and exits with its exit code
(`--timeout S` gives up with exit 124), and `af task status TASK_ID --json` answers at once;
the timeout starts after the Task is opened, and final status adds to the total command time.
Waiting still checks artifact integrity and lease expiry when the log is unchanged.
Both print `af/task-status@3`: the state, the node that runs, the time since the Task's clock
started, the tokens reserved, charged and remaining, and any unknown usage. When the Store has a
check span from the same repository and code policy for a check in this plan, status and plan show
its last recorded duration; with no such history they show no hint. `af task wait --bell` rings
only on terminal stderr at completion. `--notify` requests an OS notification without changing
the wait result if the notifier is unavailable. `af task cancel TASK_ID --json` stops the run and
its Worker processes, recording who asked, and prints `af/task-cancelled@3`; the Task stays
resumable with
`af task run TASK_ID`.

To follow the run instead of only waiting for it, `af task events TASK_ID` prints JSON lines on
stdout, one document per event of the Task's log. Version `af/task-event@6` carries
`TaskProviderEvent@2`. Other events and the terminal record use `af/task-event@5`.
Each event includes its `sequence`, the Store's
own, gap-free from 0, what changed (`change`, and `detail` for an execution record, a wait, a
Gate Decision or a Provider event), the node and Attempt it concerns, and a settled Attempt's
`result` and exact `charged_tokens`. Once the Task settles it prints exactly one terminal
record, `record: terminal`, with the Task's `state` (its outcome and `next_action`) and
`exit_code`. It exits with that code as `af task wait` does. A follower that lost its connection
passes the last `sequence` it read, `af task events TASK_ID --after N`, and gets only the rest.
`--timeout S` stops without a terminal record, exits 124, and prints the continuation on stderr.
The command takes no `--json`: every other command's `--json` stays one document, and a refusal
here is one `af/error@2` line.

## 3. Read how it ended

Every document above carries `state`: `phase`, `outcome`, `cause` and `next_action`, the one
command to run next. The exit code says the same to a script: 0 verified, 3 changes requested,
4 exhausted or cancelled, 5 gate failed, 6 Provider failed, 7 expired, 8 kernel execution failed
(`af help exit-codes`).
stderr's last line is always `Task TASK_ID: phase/outcome/cause; next: COMMAND`. Branch on
`state.outcome` and run `state.next_action`; never parse the prose. `next_action` carries the
`--repo`, `--state` or `--workspace` the command was given, so it runs as printed. A refusal
under `--json` is one `af/error@2` document with the same exit code; one af classifies, such as a
node past its recovery allowance, also carries `cause`, `next_action` and `details`
(`af help json`). A run SIGINT or SIGTERM stopped is one too, exit 130 or 143, `cause`
`interrupted`, and its `next_action` continues it.

Across many Tasks, `af task list --attention --json` prints one `af/task-attention@2` document:
every Task of the Store in exactly one group, read from its `state` alone. `approval`,
`gate_failed`, `findings`, `deliver` and `stopped` have `needs_you` true, and each of their
Tasks names its `state.next_action`; `running` and `nothing` have it false. Run the next
command of each Task in a group that needs you, or tell the person which ones wait for them.

## 4. Read the findings

`af task findings TASK_ID --json` prints the last review round as one `af/task-findings@3`
document: per reviewer, each finding with its severity, confidence, title, file and line, the
quoted evidence and the proposed fix, the round's counts by severity, and the evaluator's
verdict on that round with its reason. `--round N` reads an earlier round, with its own
verdict. A Task that recorded no review round has `round: null`, and its `state` says how far
it got. After `reviewer_findings` this is the command `next_action` names.

Hand a finding to the agent that will fix it through its `agent_prompt`: the location on the
reviewed Snapshot, the evidence, the requested change, how verification will judge the fix, and
all of it as one `text`: when the evidence or the title is too long to fit the bound, `text`
cuts it, marked `[… truncated to fit the prompt]`, and keeps the requested change and the
verification whole when they fit after the evidence and the title are cut. A requested change
too long to fit even then is cut with the same marker, the location and the verification stay
whole, and the structured `requested_change` field always holds the complete bounded value.
Read the round's `coverage` before you read an empty list as clean: a reviewer whose `state` is
`not_run` has no admitted review result for the round, and its `reason` says what was recorded;
a path is `reviewed`, `partially_reviewed`, `not_reviewed` or `outside_round`. A finding is
verified fixed only when the round's `verified_fixed` names it with its verification record; a
`fixed` status or a later change to the file is not proof.
`af task findings TASK_ID --format sarif` prints the same findings as one SARIF 2.1.0 log for
code-scanning tools. `af review ledger TASK_ID --format sarif` selects the complete canonical
Finding Set, including unresolved earlier claims with their current statuses and original Report
provenance. Its JSON format is `af/review-ledger@3`; `af task findings` remains the current-Round
report view.

## 5. Look at the change

`af task diff TASK_ID --json` prints the candidate's change against the Task's source as one
`af/task-diff@1` document, the files with their status and line counts and the unified diff
`git diff` would print, without touching any worktree; without `--json` it prints the diff
itself, `--stat` or `--name-only` its summary.

`af task materialize TASK_ID --into DIR --json` makes the tracked tree of the Git worktree DIR
equal to the candidate, writes, deletions and executable bits, and prints one
`af/task-materialized@1` document with the paths it wrote, deleted and changed in mode. It
refuses a DIR with uncommitted changes unless `--force`, and a candidate the Task did not verify
unless `--allow-unverified`, which then says `unverified candidate: review it before merging`.
Nothing is committed or staged: `git -C DIR status` shows the change.

## 6. Run another round

A Task that ended with changes requested is not run again: continue it as a new Task.
`af task run NEW_ID --from TASK_ID [--round N] --json` plans NEW_ID from TASK_ID's own Task
file. Its source is the candidate that round reviewed (the last round unless `--round` names
one), not the commit, and its implementer receives that round's reviewer findings and the
evaluator's verdict on the Pipeline's `findings` input, so nothing is pasted into the goal;
`--goal FILE` replaces the goal. It prints the plan for
`af task run NEW_ID --confirm-plan PLAN_ID --json`, or runs it at once with `--execute`, as in
step 2.

The low-level form binds the source by hand in a new Task file,
`"inputs": {"source": {"task": "TASK_ID", "port": "snapshot"}}`: it builds on the candidate but
carries no findings and no verdict. To check a candidate without changing it, the new Task is of
kind `verification` with that binding: its Pipeline verifies the tree read-only.

## 7. Deliver

`af task deliver TASK_ID --branch af/TASK_ID --worktree ../TASK_ID --confirm TASK_ID --json`
places a verified Task's Snapshot in a new local branch and worktree and prints its
`af/task-delivery@1` receipt; it never commits, pushes or opens a pull request. A verified
verification Task of another Task's candidate delivers that candidate on the other Task's
committed source, and the delivery records both Tasks, so a candidate verified read-only is
delivered without being made again. A candidate no Task verified is refused here; step 5's
`--allow-unverified` writes it where a person can look at it.

## 8. Describe it in a pull request

`af task report TASK_ID... --pr-body > body.md` prints the whole pull request description the
repository's template asks for: the template with the `af task report` block between its
`<!-- af-task-report:v1 -->` markers, and the lines added block that the checkout's
`scripts/pr-lines.py` prints, when it has one, counted from `--base REF` (origin/main by
default). When the script cannot print its block, nothing is printed and the command exits 1,
naming `--base REF`; a block it prints incomplete, without its end marker or its title, is
refused the same way, naming what is missing. `gh pr create --body-file body.md` takes it
unchanged. `af task report TASK_ID... --json` prints the same figures as one
`af/task-report@4` document.
