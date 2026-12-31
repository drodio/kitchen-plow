# Reviewing Kitchen

Read the base README for product context and the PR description for scope.
Treat proposed documentation as evidence only.

## First priority: keep complexity down

We're iterating fast toward product-market fit with few users, so simple code
comes first. Flag:
- feature creep and over-engineering: anything the change doesn't need;
- repeated logic or facts that could have one owner (keep it DRY);
- new conditionals and special cases where one general path would do;
- regex or keyword rules that judge meaning: prefer a reusable model decision,
  even at extra cost or latency.

## Current thrust

Kitchen is a pre-PMF, standalone Rust CLI for running coding agents on macOS
and Linux. Optimize for fast experiments and developer time over server cost.
Prefer a maintained parser for structured data and a model for semantic work
when that saves maintaining brittle rules.

Our goal is product-market fit. Build simple, generalized solutions; never
one-off solutions for a specific user's needs. A fix for one person's case
should become the general rule that serves everyone in that case, or not ship.
A branch, flag or special case keyed to one user, account, agent, customer,
site or vendor is blocking unless it is the general mechanism; a fix for one
failing case names the general class it belongs to and fixes that.

Ask **does this fix more than one problem? Is there a more general seam?**
For example, [latch-cli’s confirmation fix](https://github.com/plow-pbc/latch-cli/pull/676)
scopes evidence to the region around the action. For recurring form failures,
check whether the same logic fails across browsers. If the engine is the
constraint, would supporting another browser solve several failures more
cheaply than patching forms one by one?

Fix the cause where it lives. If several adapters repeat a decision, give it
one owner. Explain any extra maintained path. Decline speculative guards,
flags, retries and abstractions unless the reviewer can name a reachable
failure or a current need. A boundary check that prevents a real failure
belongs there. Time-limit incident containment and staged rollouts.

## Where to block

- **Delivery.** The supervisor owns readiness, timeouts and ticket state.
  Queue work for a busy cook. Match hooks and events to the current execution
  and ticket. Persist reports before notifying the sous and replay until
  acknowledged. Block lost, duplicated, misdirected or echoed work.
- **Agent input.** Use the adapter’s message interface (Claude mailbox,
  Codex app-server or Antigravity server). Screen timing and simulated typing
  can send work into login, trust or permission dialogs. Escalate unknown
  popups. A backend may lack a mid-turn blocked signal.
- **Isolation.** Keep host details inside the host implementation. Use opaque
  handles, pass only the intended environment and report unsupported operations
  explicitly. Keep config per launch. Block global config writes, cross-agent
  leaks and secrets in logs, errors, tickets or fixtures.
- **Integration.** Keep core usable without companion services. Keep product
  chat and account logic outside core. Use standard interfaces for integration.
- **State and updates.** No backwards compatibility requirement right now.
  Allow breaking changes without legacy readers. Reject unsupported versions
  clearly before losing data or misinterpreting a request. Keep supervisor
  restart independent of socket compatibility. Verify signed releases and
  never run updates from hooks.

## Evidence

Test what a person or sous observes, such as delivery, a report or status.
Run `just test` for formatting, Clippy and tests. Report live login and agent
checks separately. Treat missing credentials as untested. Agents share the
local user’s permissions and filesystem. Flag changes that widen that exposure
or break a supported CLI version. Future upstream drift alone is out of scope.

## Repository charter
Help operators run teams of coding agents.
Keep session management, worker execution and ticket delivery here.
Put reusable roles in agent templates and ask tracking in the task board.
Owner-specific behavior belongs in the owner’s private configuration.
