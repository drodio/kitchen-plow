# Kitchen

Run a team of Claude Code, Codex, Google Antigravity (`agy`) and Hermes agents, led by a Claude Code session you talk to.

The session you talk to is the **sous**. The sous hands **tickets** (tasks) to **cooks** (coding agents) and
reads their **reports** when they finish.

## Install

```sh
curl -fsSL https://github.com/plow-pbc/kitchen/releases/latest/download/install.sh | sh
```

The installer downloads the right build for your machine, checks its checksum, and puts `kitchen` in
`~/.local/bin`. It tells you if that folder isn't on your PATH. Or download the binary for your platform from the
[latest release](https://github.com/plow-pbc/kitchen/releases/latest).

You need macOS or Linux and Claude Code, installed and logged in, plus tmux for agents run the default way, or a
running Rex app for [agents run in Rex](#running-agents-in-rex). Codex is only needed for Codex cooks, and Google
Antigravity (`agy`) is only needed for `agy` cooks, and Hermes (`hermes`, with a model provider chosen in
`hermes setup`) only for Hermes cooks.

## Quick start

```sh
cd your-project
kitchen open
```

`kitchen open` starts a kitchen for this folder and puts you in a conversation with the sous. Ask for what you want
done, for example: "Hire eng to write hello.txt containing hello, verify it, and report back." The sous hires the
cook, sends the ticket and reads the report.

## Commands you'll use

| Command | What it does |
| --- | --- |
| `kitchen open` | Starts this folder's kitchen and puts you in a conversation with the sous. |
| `kitchen open --detach` | Starts the kitchen in the background. Run `kitchen open` again in the same folder to talk to the sous. |
| `kitchen open --detach --no-wait` | Same, but returns as soon as the sous starts, without waiting for it to take tickets, so you can click through Claude's first-run screens with `kitchen attach sous`. `kitchen status` shows when it is ready. |
| `kitchen attach` | Shows every cook, and lets you switch between them. Press Ctrl-b, then d, to leave. |
| `kitchen suspend` | Stops the kitchen and saves every conversation and queued ticket. `kitchen open --resume` brings it back. |
| `kitchen resume-only` | For programs: brings a stopped kitchen's agents back with their own conversations, or changes nothing. See [Bringing agents back from a program](#bringing-agents-back-from-a-program). |
| `kitchen recover-change [--check]` | Safely undo an unfinished lead model/account change, or read its supervisor's recovery capability. See [Recovering an interrupted lead change](#recovering-an-interrupted-lead-change). |
| `kitchen start-over` | Starts the sous of a stopped kitchen on a new conversation, when you want one or the old one is lost. See [Starting over](#starting-over). |
| `kitchen hold ID` | Hands out no more work, while agents keep running and new tickets queue. The answer names the tickets that had already gone out. See [Holding deliveries](#holding-deliveries). |
| `kitchen lift-hold ID` | Removes that hold. |
| `kitchen close` | Stops the kitchen and deletes its cooks, notes, tickets and reports; it can't be resumed. Your project files and the wiki are kept. Works on a stopped kitchen too. |

`kitchen open` uses exactly the folder you run it in, so each subfolder of a repository can have its own kitchen,
even inside another kitchen's folder. A subfolder's kitchen is named after the checkout's kitchen and its path
inside it, so `web/` in `myapp` is `myapp-web`, and `web/admin` is `myapp-web-admin`.
Kitchens in one repository share its wiki and keep their own notes. To get back to a kitchen, run `kitchen open`
in the folder it was opened in; in a subfolder it opens that subfolder's own kitchen.

Over a kitchen that stopped without closing, `kitchen open` refuses once the sous has had a conversation, and changes
nothing: `kitchen open --resume` goes on with that conversation, and [`kitchen start-over`](#starting-over) starts a new
one. A sous that never had a turn is simply started again.

From a shell, other commands work on the nearest kitchen at or above the folder you run them in. In a Git
repository the search stops at the checkout's top folder. Outside Git, it is only the current folder's own kitchen.
Inside an agent, commands always work on that agent's own kitchen. To be explicit, or to reach a kitchen from
anywhere, add `--kitchen` with the kitchen's name or ID; `kitchen ls` lists them. Inside a repository,
`--kitchen gui` also finds the worktree kitchen that `kitchen open gui` would open. `--kitchen NAME` matches
a kitchen's display name before its ID, while `--kitchen-id ID` matches only the exact ID from `kitchen ls`.

## Commands your sous runs for you

You rarely need these. Each prints indented JSON (`--pretty` is still accepted and changes nothing).

| Command | What it does |
| --- | --- |
| `kitchen status` | Shows every cook, what it's doing and its unread reports. |
| `kitchen hire eng` | Adds a cook named eng. `kitchen roles` lists the roles it can take. |
| `kitchen hire reviewer --backend codex` | Adds a Codex cook. |
| `kitchen hire grok --backend codex --provider openrouter --model x-ai/grok-4.7` | Adds a Codex cook that runs on another model provider (below). |
| `kitchen hire eng --account work` | Adds a Claude cook that runs under the account `work` from `kitchen.json`'s `accounts` (see [Accounts](#accounts)). |
| `kitchen move eng --account work` | Moves a Claude cook to another account, keeping its conversation; without `--account`, back to your own login (see [Accounts](#accounts)). |
| `kitchen restart eng` | Restarts a Claude agent that `kitchen status` shows held for a turn kitchen never saw end, keeping its conversation. If that turn is still running, this ends it. Other agents aren't touched. |
| `kitchen confirm-account eng` | Saves the Claude login signed in for `eng` now as its own (see [Accounts](#accounts)). |
| `kitchen hire gem --backend agy` | Adds an `agy` (Google Antigravity) cook. Needs `agy` installed and signed in; pass `--model` to pick from `agy models`. |
| `kitchen hire hal --backend hermes` | Adds a Hermes cook. Needs `hermes` installed and a model provider set up with `hermes setup`; it runs that provider's model, so it takes no `--model`. Its pane shows a transcript of its turns. |
| `kitchen ticket eng "Write hello.txt"` | Gives eng a task; it waits until eng is free. |
| `kitchen schedule add standup --at 09:00 --days mon-fri "Summarize yesterday's merged PRs."` | Sends a ticket on a recurring timer (`--every` or `--at`). Tickets the sous by default; pass `--to NAME` for a cook. With `--run CMD` it runs a command instead, ticketing only its failures; the command runs as an outside caller, so it can `kitchen ticket sous` itself. `ls`, `rm` and `resume` manage schedules. |
| `kitchen reports` | Lists unread reports. `kitchen reports --ack ID` marks one read. |
| `kitchen peek eng` | Shows a cook's screen without switching to it. |
| `kitchen transcript eng` | Prints a cursor; with `--since CURSOR`, what was said to and by a Claude or Codex cook since then, without tool calls or their output. |
| `kitchen release eng` | Frees a cook that is paused, blocked or idle but still holding a ticket. A Codex cook still working on it is stopped, with any command it left running. `still_running` in the answer says whether something may go on. |
| `kitchen resend TICKET` | Sends a ticket that was cut off, or that failed, to the same cook once more. The cook is told an earlier try may have run (see [When a ticket is cut off](#when-a-ticket-is-cut-off)). |
| `kitchen withdraw TICKET` | Takes back a ticket that is still waiting, so its agent never gets it. No report comes. It is refused once the ticket has gone to its agent. |
| `kitchen clock-out eng` | Stops a cook and marks its unfinished tickets interrupted. |
| `kitchen clock-out --idle-only eng` | Stops a cook only when the supervisor finds it idle with no unfinished work. |
| `kitchen ls` | Lists your kitchens. A kitchen's `attach_command` opens it from any folder; it is `null` while the kitchen is stopped, or before any of its agents runs in the background (a sous opened in your terminal, no cook hired yet). It asks no supervisor, so it also answers for a kitchen whose supervisor is gone; see [What `kitchen ls` reports](#what-kitchen-ls-reports). |

`kitchen help COMMAND` shows every option.

To wake the sous only when there is news, schedule a command that tickets it itself:

```sh
kitchen schedule add mail-check --every 5m --run ./check-mail.sh
```

`check-mail.sh` exits 0 and runs `kitchen ticket sous "New mail: ..."` only when there is some, so a quiet check costs
no model turn. A command runs as an outside caller, so that ticket arrives `From: outside`. A failed run (nonzero
exit, timeout) still tickets the schedule's `--to` with the end of its output, so don't print secrets.

### What `kitchen ls` reports

For each kitchen, from its saved state, with no supervisor asked:

- `lifecycle`: `running`, `suspended` or `closed`, whichever was last asked for, or `unknown` when the saved state
  doesn't say. A supervisor that dies leaves `running`, so `running` with `"running": false` beside it means it crashed
  or was killed.
- `supervisor`: the last one that served the kitchen: an `id` made at each start, its `pid`, `started` and `boot`
  (compare these, don't read them as times), its `build` and `formats`, and whether that same process is `alive`.
- `resumable`: whether `kitchen open --resume` has a sous conversation to bring back, for Claude its transcript file included; `null`
  when the state can't be read.
- `delivery`: whether work is handed out (`delivering`), the `holds` that keep it from being (`null` when they can't be
  read, which also holds), and the recovery whose release it waits for (`awaiting_release`).
- `state_format`: the format the saved state is stamped with (0 if from before stamps); `null` with no state
  file or when its stamp can't be read. A format this build doesn't support still shows its number.

For `attach_command`, `ls` also checks a running kitchen's host (`tmux has-session` in tmux). It may create Kitchen's
home and runtime folders.

For the build you run: `formats`, the newest `request` and `state` formats it reads, and `operations`, its commands.

### Holding deliveries

`kitchen hold ID` is for a program that must know nothing more goes out: choose an ID for each stop. From its answer on,
no ticket or report is delivered and no schedule starts a run, also after a restart, until `kitchen lift-hold` has
named every hold's ID. A report the sous hasn't taken yet waits too. It works whether or not the kitchen is running, and stops no agent or command already at work;
`kitchen suspend` does that.

- `handed_over` lists the tickets that were delivered before the hold and weren't finished then. It is `null` when the
  saved state couldn't be read. If the answer is lost, run the same command again: it gives the same list.
- A command that fails has confirmed nothing, for instance when the running supervisor is from an older build or a
  waiting report couldn't be taken back. Run it again.
- A build without `hold` in `kitchen ls`'s `operations` ignores a hold, so don't start the kitchen with one.

`kitchen start-delivery ATTEMPT` hands out the work of a kitchen brought back by a recovery, whose `delivery` in
`kitchen ls` names the attempt it waits for as `awaiting_release`. Its `code` is `released`; `stopped` while the kitchen
is held, which leaves the hold and delivers nothing later either; or `unknown_attempt` for any other recovery.

### Bringing agents back from a program

Neither `kitchen open --resume` nor `kitchen resume-only` replaces a conversation it can't resume. `resume-only` also
changes nothing when it fails: the sous comes back on its saved conversation, or the saved kitchen stays exactly as it
was. Its new process is saved only once it has checked in, within 60 seconds, on that conversation. If it exits, takes
longer or opens another one, Kitchen stops it. The answer is JSON with a `code`, a `text` for people and, once the
sous is back, an `attempt`. No ticket, report or scheduled run goes out until `kitchen start-delivery ATTEMPT`, also
after a later `kitchen open`. Runs and tickets for a cook that is still coming back wait for it.

| `code` | Meaning |
|---|---|
| `resumed`, `already_running` | The sous is back, or never stopped. `cooks` lists the stopped cooks that now follow, one at a time. With `already_running`, `attempt` is `null` when the kitchen isn't waiting for a release: work is going out already, and those cooks get their tickets as soon as they are back. |
| `starting` | The sous is starting already, or Kitchen is restarting it. If another call is bringing it back, `attempt` names that one. Ask again to learn how it went. |
| `busy` | A `kitchen open`, a `kitchen start-over`, or something that gives no answer, is using the kitchen. For `start-over`, also a sous that is moving between Claude and Codex. |
| `stopped`, `suspended`, `closed` | A `kitchen hold` is in place (cooks still to follow wait until it is lifted), or the kitchen was suspended or closed meanwhile. A suspended kitchen itself can be resumed. |
| `nothing_saved` | There is no saved sous. |
| `folder_missing`, `runtime_missing` | Its folder can't be opened, or Claude Code isn't found. |
| `conversation_missing`, `conversation_unreadable` | The saved conversation isn't there, can't be read, or Claude opened another one. |
| `not_signed_in`, `binding_mismatch`, `binding_unknown` | Its login is signed out, is someone else's now, or can't be compared with the one it ran on. Or a change of its account or model wasn't finished. |
| `version_unsupported` | The saved kitchen, or its running supervisor, is from another build that this one can't work with. |
| `survivor_unknown` | A Claude of this kitchen still runs, and Kitchen can't match it to a saved agent. |
| `start_timed_out` | Claude exited, or didn't check in in time. |
| `still_exiting` | A process Kitchen started can't be confirmed gone yet. Nothing else starts until it is. If Kitchen was restarting the sous when its supervisor died, `text` says that `kitchen open --resume` finishes it. |

- Any other failure is an ordinary error, and also leaves the saved kitchen as it was. So is a sous on Codex, or one that
  was still moving between Claude and Codex: `kitchen open --resume` brings those back.
- A cook that can't come back keeps its record and tickets, and the sous gets a report saying why. Another
  `resume-only` tries it again; `kitchen open --resume` starts the cooks its own way instead.
- If the supervisor dies partway, run it again: it goes on with the sous that is starting, or stops it first. Any other
  start stops it first too, so there are never two.
- The supervisor it starts gets only a few of your shell's variables, such as `PATH` and `HOME`. Each agent's login comes from
  the saved kitchen.

### Recovering an interrupted lead change

Only when `kitchen ls` advertises `recover-change`, `kitchen recover-change` rolls back an unfinished
lead model/account change and resumes the original saved conversation on its original account and model.
A ready original lead that has not been stopped is kept in place. An exiting or rejected replacement must be gone
before another process starts. It refuses if the original account, binding or conversation cannot be verified.
It never falls back to a new conversation or a different account. The exact original transcript path is saved before a change can copy it.
An older failed account change without that record is kept and refused as `binding_unknown`; no account-folder
path is guessed. A failed start leaves the saved change and queue
untouched. Like `resume-only`, it commits only after the same session checks in, returns `resumed` with an
`attempt`, and holds waiting work until `kitchen start-delivery ATTEMPT`. Asking again after a lost answer is safe.

Programs that change a lead's model or account must require this operation and a successful read-only
`kitchen recover-change --check` from the running supervisor before asking for the change. The check never starts
a supervisor; a newer client attached to an older supervisor cannot grant this permission.
Use `lead-model --recoverable MODEL` and `move --cutover --recoverable --account NAME -- sous` for
those changes: they send distinct requests, so an old supervisor refuses rather than ignoring a new field,
even if it replaced the checked supervisor before the mutation.

A sous on Codex changes model without a restart, so there is nothing to undo. While the sous
[moves between Claude and Codex](#accounts), `recover-change` answers `busy`: a move that fails goes back by itself.

Its request and response examples are in `tests/contracts/recover-change.json`.

### Starting over

`kitchen start-over` starts the sous of a stopped kitchen on a new conversation. It is for a person to decide: programs
and agents don't run it on their own, because the sous forgets the old conversation and Kitchen can't go back to it. A
missing conversation can also be on a disk that isn't connected, so look for it first.

It goes as `resume-only` does, with the same codes, and stops the new sous and changes nothing if that doesn't check in.
It uses the login, model and effort the sous had; a change of account or model that wasn't finished is dropped. What
differs:

- `started_over` means it worked. `replaced` gives the old `session` and `transcript`, and `archive.jsonl` in the
  kitchen's folder gets the old sous's record. The transcript file itself isn't touched.
- `already_running` means the sous is still up, and nothing was changed.
- A supervisor it starts takes your shell's variables, as `kitchen open` does, so a login or API address set there works.
- A sous on Codex can't start over yet. To move it to Claude on a new conversation, run `kitchen open --resume` and then,
  even if that fails, `kitchen lead-model --backend claude`.
- Cooks, notes and waiting tickets stay. `uncertain` lists the tickets that may already have run, which are
  [never sent again by themselves](#when-a-ticket-is-cut-off).
- Work goes out after `kitchen start-delivery ATTEMPT`, as after `resume-only`.

A cook that can't be resumed keeps its record and tickets. To start it on a new conversation,
clock it out, which marks its unfinished tickets interrupted, and hire it again.

## When a ticket is cut off

Kitchen saves each try at a ticket before it sends it. If a crash, an exit or an error leaves it unsure whether the
cook took the ticket, it doesn't send it again by itself. In `kitchen status --full`, a ticket's `standing` is:

- `waiting`: goes out when the cook is free. A ticket Kitchen can prove was never taken comes back here.
- `running`: with the cook now.
- `finished`: answered. It is never sent again.
- `failed`: its turn failed, or it never reached the cook, as when you withdrew it.
- `uncertain`: it may have run in full, in part or not at all. Look at the cook's conversation, then leave it or run
  `kitchen resend TICKET`. Kitchen keeps it for a week.

`attempts` lists each try. For one that was cut off, `ended_by` says by what, when Kitchen knows:

- `restart`: its cook or Kitchen itself stopped or was restarted, in a crash or with `kitchen suspend`.
- `release`, `clock_out`: you released the cook, or it was clocked out or replaced.
- `interrupt`: someone stopped the turn in the cook's window.
- `delivery`: the cook's backend refused the ticket, gave an error for it or didn't confirm it.

`kitchen resend TICKET --after N` sends the ticket only if N is still its latest try. Otherwise it changes nothing and
answers with the latest, so a script can ask twice and get one more try.

A report's `attempt` says which try it answers. If the first try answers late, before the
second is taken, the second is dropped. If both answer, you get both reports, and the later one says the work may have been
done twice.

## Worktrees

Each Git worktree gets its own kitchen. Inside a checkout, `kitchen open gui` opens the kitchen of the worktree
`gui`, adding it on branch `gui` if it doesn't exist yet. Where the worktree goes depends on the layout:

- In a plain clone at `~/src/myapp`, it is `~/src/myapp-gui`, beside the clone.
- Where checkouts share a bare repository, such as `~/src/myapp/.bare` with `~/src/myapp/main`, it is
  `~/src/myapp/gui`, beside the checkout.

It works the same from any worktree of the repository. The name must be a single folder name, so a branch such as
`feat/x` can't be opened this way.

`kitchen close` deletes the kitchen: its cooks, their conversations, notes, tickets and reports are gone, and it
leaves `kitchen ls`. Your project files and the wiki are kept, and opening the folder again starts a new kitchen with
the same wiki. To stop a kitchen and come back to it later, use `kitchen suspend` instead. Close warns when it deletes
reports the sous hasn't read. If a cook may still be running, close keeps the kitchen so a later close can stop it.
A close interrupted while deleting can leave the kitchen's folder in `deleting` under KITCHEN_HOME; remove it by hand.

`kitchen close` also removes a worktree it added, unless a cook is still running there, it has files Git isn't tracking
or hasn't committed, or its HEAD is a detached commit that no branch or tag contains. The branch is always kept.

The checkout you run `kitchen open gui` from can hold two scripts in its `.kitchen/` folder. Both run inside the new
worktree, with `KITCHEN_NAME` and `KITCHEN_SOURCE` (that checkout) set. `on-open.sh` runs the first time the kitchen
opens. `on-close.sh` runs before `kitchen close`; use it to delete build output so the worktree can be removed.

## Updating

```sh
kitchen update
```

This replaces `kitchen` with the newest release and restarts running kitchens on it. Your cooks keep running. A
`kitchen` you built from source can't update itself; install a release instead.

Its answer says `"finished": false` and names the kitchens under `not_restarted` when some still run the old build or
stayed stopped; `warnings` says what to do about each.

## Restarting with Rex

[Rex](https://www.superlogical.com/rex/docs) can resume a foreground sous in the same pane after a restart. Add this
rule to `~/.config/rex/init.lua`. Replace the command path with the output of `realpath "$(command -v kitchen)"`, set
`dir` to the project directory you trust, and run `rex config reload`. If you set `KITCHEN_HOME`, make sure restored
panes use the same value.

```lua
rex.set("resume.trust.kitchen", {
  command = { "/absolute/path/to/kitchen", "open", "--resume" },
  dir = "~/code",
})
```

## Running agents in Rex

Agents run in tmux by default. To run a kitchen's agents as tabs of a [Rex](https://www.superlogical.com/rex/docs)
session instead, with no tmux involved, put `host = "rex"` in the project's `.kitchen/config.toml` (or in
`~/.kitchen/config.toml` for every kitchen) before opening it. Rex tabs are grouped in a session named `kitchen NAME`.
Use `kitchen attach NAME` to select a hosted agent's tab in the Rex app on this Mac.
The Rex app must be running; tmux isn't needed. `kitchen open --detach` starts the sous as a tab of that session,
while plain `kitchen open` keeps the sous in your current terminal and opens only cooks in Rex.
Each kitchen keeps the host its first open chose until it closes, so a changed setting applies to
kitchens opened after it. Restarting or updating Rex ends its tabs and the agents in
them.

## Where things live

Kitchen keeps its state in `~/.kitchen`; set `KITCHEN_HOME` to use another folder. Each kitchen has **notes**, which
are deleted on close, and every worktree of a repository shares one **wiki**, which close keeps. Cooks find them in
`$KITCHEN_NOTES` and `$KITCHEN_WIKI`.

By default, agents keep their permission checks: Claude runs in auto mode, and Codex in its sandbox with approvals.
To turn them off, put `permissions = "yolo"` in `~/.kitchen/config.toml` or in a project's `.kitchen/config.toml`.
A change applies to agents that start after it: a new kitchen's sous, newly hired cooks, and agents that
`kitchen open --resume` restarts. Agents already running keep the setting they started with; to apply it to them, run
`kitchen suspend`, then `kitchen open --resume`. `kitchen config` shows which file set it, and `kitchen status` shows
any agent set to `yolo`.

## Custom roles

Every cook's prompt starts with how to work with the sous and report; the built-in `bare` role is that alone, for
strong models. A custom role adds your own text to it. Put it in `$KITCHEN_WIKI/roles/NAME.md` for this repository's
kitchens or `$KITCHEN_HOME/roles/NAME.md` (by default `~/.kitchen/roles`) for all of them (the wiki's wins on a name
clash), then `kitchen hire cook --role NAME`:

```markdown
+++
description = "Use when the work touches the billing service."
+++
Run `make check` before reporting. Never touch the migrations folder.
```

The file name is the role's only name, using only `a-z`, `0-9`, `_` or `-`; built-in role names, `sous`, `cook` and
`review-*` are reserved. The frontmatter holds `description` and optional `tags`. `kitchen roles` lists custom roles
for the kitchen it finds (or `--kitchen`), and each unusable file under `errors` with the reason; such a file blocks
hiring, and restoring Claude or agy cooks, only with its role. An edited role reaches Claude and agy cooks when they
next launch, and Codex cooks only when they are hired again: a saved Codex thread resumes with the role text it was
hired with, even if its file is now unusable. The sous's prompt lists only the built-in roles; it reads custom ones
from `kitchen roles --json`.

## What agents get

Each agent gets what its CLI gives the folder it works in: your settings, the folder's project and local settings,
installed plugins, `.mcp.json` servers and claude.ai connectors. To add or take away something for the sous or the
cooks, put `.kitchen.json` in the kitchen's folder (for `kitchen open NAME`, the checkout you ran it in). Each role
has a `claude` block, whose `settings` are Claude's own settings, passed for that launch only; your saved config is
never written. `cooks` can also have an `agy` block with the same three keys, for agy cooks, and a `codex` block for
Codex cooks:

```json
{
  "sous": {
    "claude": {
      "pluginDirs": ["tools/sous-plugin"],
      "mcpServers": { "finances": { "type": "http", "url": "https://example.com/mcp" } }
    }
  },
  "cooks": {
    "claude": {
      "settings": {
        "enabledPlugins": { "texts@example-marketplace": false },
        "deniedMcpServers": [{ "serverName": "mail-archive" }],
        "disableClaudeAiConnectors": true,
        "env": { "LOG_LEVEL": "debug" }
      }
    }
  }
}
```

`cooks.codex` takes Codex's own `config`, `mcpServers` and `env`, read when a Codex cook is hired and sent with each
of its threads; an edit applies when the cook is hired again. An `mcpServers` name that is also one of your Codex
servers stops the hire, but a same-name entry in `config` merges with yours and keeps fields such as its headers.

A Codex cook can run on another provider that speaks the Responses API, such as OpenRouter. Define the provider in
Codex's own `config.toml` (in `~/.codex`, or in the account's `codex_home`). A defined provider changes nothing until a
cook is hired with `--provider ID` and the provider's model ID in `--model`; other Codex cooks stay on your default.
Give the key through `auth.command`, never as a literal token, because that file is plain text. On a Mac this reads it
from the Keychain:

```toml
[model_providers.openrouter]
name = "OpenRouter"
base_url = "https://openrouter.ai/api/v1"

[model_providers.openrouter.auth]
command = "security"
args = ["find-generic-password", "-s", "openrouter", "-w"]
```

Kitchen refuses a hire whose provider Codex neither has built in nor finds in its `config.toml`. Defining it in
`kitchen.json` isn't enough, because Codex opens the cook's window without that file's `config`.

The cook keeps its provider when it resumes, and `kitchen status` shows it.
Codex refuses an ID it doesn't know when the cook starts. Codex's default model and the tier shorthands (sol, luna,
astra) are OpenAI models, so `--provider` needs the provider's model ID in `--model`. Hiring still needs `codex login`.

`pluginDirs` load plugin folders (relative to the kitchen folder) without installing them, `mcpServers` adds servers
in the `.mcp.json` format, and environment variables go in Claude's own `settings.env`. Claude and agy agents read the
file each time they launch; a resumed Codex cook keeps its hire's settings. A file that isn't valid JSON of this shape
stops `kitchen open` and `kitchen hire` before any agent starts, and stops a launch. Kitchen's own settings, such as its
`statusLine` and permission rules, go over the file's. Kitchen also sets `env.BASH_MAX_TIMEOUT_MS` to `3600000`, so a
Claude agent's Bash call may take an explicit timeout of up to an hour (the default stays 2 minutes); the file's
`settings.env` can change it.

For something every kitchen's agents get, such as a plugin for every sous, put a file of the same format at
`kitchen.json` in the kitchen root (`~/.kitchen/kitchen.json`, or `$KITCHEN_HOME/kitchen.json`). Each agent gets the
folder's `.kitchen.json` laid over it: settings and Codex `config` merge key by key with the folder's value winning
(lists keep the entries of both), and plugin folders add up. A Codex variable, whether set in `env` or in `config`'s
`shell_environment_policy.set` under any spelling, takes the folder's value when both files set it. A server the folder names,
in `mcpServers` or in Codex's `config`, is the folder's server alone, so none of the global server's fields, such as
its headers, carry over; for agy cooks a folder plugin replaces a global plugin of the same folder name. Edits reach
Claude and agy agents at their next launch and Codex cooks when they are hired again. `kitchen update` restarts running
kitchens on the new build; after installing another way, `kitchen update --restart-supervisors` does the same.

Every kitchen's agents get the global file's servers and plugins, so kitchen refuses it unless it is a regular file
at that path, not a symlink, that you own and whose mode gives group and others no access: create it owner-only (`touch` it, then `chmod 600` it) before you
put credentials in it. Kitchen doesn't read macOS ACLs. On macOS, check the global file for ACL entries with
`ls -le "${KITCHEN_HOME:-$HOME/.kitchen}/kitchen.json"`. Keep every global plugin folder, relative or absolute, its
contents and any symlink targets where no other account can write. The global file's `pluginDirs` are relative to the
kitchen root, so kitchen refuses relative ones unless you own the root and its mode gives group and others no write
access; on a root others can write, give absolute paths.

For agy cooks, `settings` are agy's own `--settings` keys (with any other key agy won't start and the cook shows as
exited), plugin folders are copied into the cook's workspace, and `mcpServers` become that workspace's
`.agents/mcp_config.json`.

If the folder has a `.mcp.json`, set `"enableAllProjectMcpServers": true` in both roles' `settings`. Without it, a cook
in a folder with unapproved `.mcp.json` servers stops at Claude's approval prompt and its hire times out (`kitchen peek`
shows the prompt). To keep a server from a role, also list it in that role's `"disabledMcpjsonServers"`. Closing a
kitchen while an agent sits at that prompt can make Claude write `disabledMcpjsonServers` to the folder's
`.claude/settings.local.json`, which then applies to the sous too.

A kitchen that kept claude.ai connectors to the sous with the old `.mcp.kitchen.json` setting `"connectors": "sous"`
should now set `"disableClaudeAiConnectors": true` in `cooks.claude.settings`.

### Accounts

To run some Claude cooks under another Claude account, name each account in `accounts` with a `launcher`: a command
kitchen starts the cook through, with Claude's whole command line as its arguments. The launcher selects the account
and then runs that command line, so no credential passes through kitchen:

```json
{"accounts": {
  "work": {"launcher": ["/usr/bin/env", "CLAUDE_CONFIG_DIR=/Users/me/.claude-work"]},
  "team": {"launcher": ["/Users/me/bin/claude-team"]}
}}
```

Here `work` uses a configuration folder you logged in to once with `CLAUDE_CONFIG_DIR=/Users/me/.claude-work claude`,
and `claude-team` is your own script that, for example, reads a `claude setup-token` token from a password manager,
exports it as `CLAUDE_CODE_OAUTH_TOKEN` and runs `exec "$@"`. Claude can't open Remote Control with such a token.
Kitchen starts a launcher without the supervisor's own Claude login: every `ANTHROPIC_*`, `CLAUDE_CODE_OAUTH_*`,
`CLAUDE_CODE_USE_*` and `AWS_*` variable is cleared, and `CLAUDE_CONFIG_DIR` names a clean folder kitchen keeps for the
account (`accounts/NAME` in the kitchen's instance folder), so the default account's `~/.claude` settings don't apply.
A launcher may set its own `CLAUDE_CONFIG_DIR` instead.
An account supports two kinds of login: a subscription login kept in its configuration folder, or credentials its
launcher passes explicitly (a token, or a cloud provider's keys). Logins stored outside that folder are not supported:
a keyless Claude Console sign-in, and the Google and Azure default credentials (gcloud's application default
credentials, `GOOGLE_APPLICATION_CREDENTIALS`, Azure's default chain) that Vertex and Foundry would otherwise fall back
to, so a Vertex or Foundry launcher must pass its credentials explicitly. A new account folder starts at Claude's
first-run screens; run `kitchen attach <cook>` once to answer them.
A launcher must `exec` its arguments: kitchen matches Claude's hooks to the cook by its process, so a launcher that
stays running as Claude's parent loses the cook's reports. `kitchen hire eng --account work` hires the cook under
`work`; the cook keeps its account when it is resumed or restarted, and `kitchen status` shows it. A launcher runs a
command, so only the global `kitchen.json` may name accounts, and a folder's `.kitchen.json` that names any is refused.
For a Codex account, name its existing login folder instead of a launcher:

```json
{"accounts": {
  "codex-work": {"codex_home": "/Users/me/.codex-work"}
}}
```

Sign in once with `CODEX_HOME=/Users/me/.codex-work codex login`, then use
`kitchen hire eng --backend codex --account codex-work`. A relative `codex_home` is relative to the global
`kitchen.json`; `~` is a literal path component, not a home-directory expansion. The folder must exist. Codex owns
its authentication files and tokens; kitchen does not copy or inspect `auth.json`.
The login check, app-server daemon, terminal UI and thread command environment all use this folder. Each canonical
folder gets one client and Codex daemon; aliases of the same folder share it. Different folders have independent
connections, event routing and reconnects, even when their daemons return the same thread IDs. A disconnected account
does not take another account's cooks offline. A named profile cannot point at the default `CODEX_HOME`: use the
default login without `--account`, or sign in in a separate folder. This prevents daemon authentication from
depending on which cook was hired first. Named accounts do not inherit `OPENAI_*` or `CODEX_*` login variables
from the supervisor; their own `CODEX_HOME` is set explicitly. Explicit account configuration still belongs to you.
The account name stays on the cook across resume and supervisor restart; keep a name pointing at the same login
folder rather than retargeting it to a different account. A cook without `--account` keeps the normal Codex login.

Accounts support Claude and Codex cooks; agy and Hermes cooks refuse `--account`. Only the private global `kitchen.json` may
name accounts. This build writes state format 20, which an older build refuses: it would drop a cook's model
provider, and before format 18 it can't run a sous on Codex. Keep a full state backup before upgrading; reverting only
the binary is insufficient.

`kitchen move eng --account work` moves a running Claude cook to another account, for example when its account reaches
a plan limit. Once its current turn ends, before any waiting ticket starts, kitchen stops the cook, copies its conversation into the new account's
configuration folder and relaunches it there with `--resume`; a cook paused on a limit moves at once and its pause is cleared.
Without `--account` the cook moves back to your own login. If the move fails before kitchen stops the cook, the cook
stays on the account it runs on, `kitchen status` says why, and you can run the same move again. If an account
launcher sets its own `CLAUDE_CONFIG_DIR`, set the account's `config_dir` in global `kitchen.json` to that same
existing absolute path so Kitchen can put the conversation where Claude resumes it. Before it stops a running agent,
with or without `--cutover`, Kitchen runs the launcher once with a command that prints that folder. If the two differ,
or the launcher can't start the command within 30 seconds, the move is refused and the agent keeps running. Codex cooks can't move; clock one out and hire it again.

`kitchen move --cutover --account work -- sous` changes the sous account immediately, interrupting its current turn.
Kitchen resumes the saved conversation and asks the sous to continue the interrupted work from it. Tickets waiting to
be delivered and unread reports stay with the sous. To return to your own login, run `kitchen move --cutover -- sous`.
The sous's `lead_cutover` status shows its effective account and whether a move is in progress. That account changes
once Claude checks in on the saved conversation. Claude may ask which account to use and go on in a copy of the
conversation, under a new session id: Kitchen accepts that copy as the same sous, and keeps the original to come back to
until the copy's file exists. It refuses any other conversation. If the cutover fails before stopping the original sous,
it keeps working on its current login. If a replacement cannot resume, Kitchen keeps the conversation and queue, stops
the failed replacement, and shows the startup error in status. Run `kitchen open --resume` after it exits to restore
the previous login, or use `kitchen move --cutover` to retry the change or select another login.

`kitchen lead-model opus` restarts the sous on another Claude model in the same way: at once, on its account, with its
conversation, waiting tickets and unread reports. `kitchen lead-model default` goes back to Claude Code's default model.
The model in `kitchen status` changes once Claude checks in; after a failed change, `kitchen open --resume` restores the
previous one.

`kitchen lead-model --backend codex` moves the sous to Codex, and `kitchen lead-model --backend claude` moves it back, for
example when one of them reaches a usage limit. Add a model (`kitchen lead-model --backend codex sol`) or `--effort`, or
leave them out for what the sous last had there; Claude also goes back to the account it had. Neither can open the
other's conversation, so the new sous starts a fresh one. Kitchen itself writes its handoff, since the old sous may have
no usage left to: `sous-handoff.md` in the kitchen's notes lists the cooks, the unfinished tickets and the last messages
of the old conversation, and the new sous is told to read it first. Waiting tickets and unread reports then reach it as
usual. Kitchen first checks that the other backend is signed in and answers. Then it stops the old sous, interrupting any
turn, and starts the new one; `lead_switch` in `kitchen status` shows the move until the new sous has checked in. If it
can't start, Kitchen resumes the old sous in its own conversation and tells it why. If that conversation can't be
opened either, the sous stays stopped, `kitchen status` says what to run, and its conversation and queue are kept. The new
sous runs in the background, even if the old one had a terminal: `kitchen attach sous` shows it. In a suspended kitchen
whose sous can't resume, the move brings back the sous alone, and `kitchen open --resume` then restarts the cooks.

A new kitchen can start on Codex: `kitchen open --backend codex`. A Codex sous gets its tickets and reports as turns, one
at a time, and `kitchen open --resume` reopens its conversation. Its sandbox has network access, which a command needs to
reach Kitchen's socket. `kitchen lead-model gpt-6-sol` changes its model from the next turn, without a restart.
While Codex refuses its messages, `kitchen status` shows the sous blocked with the reason, and Kitchen keeps them and
tries again. A message Codex refuses while it takes others is given up on, and the sous is told.

Kitchen saves the login each Claude or Codex agent is hired on or moved to, and starts it on that one again whichever
shell runs `kitchen open`. Your own login for a kitchen is the one its sous was opened on: another `CLAUDE_CONFIG_DIR` or
`CODEX_HOME` in the shell that starts the supervisor later has no effect, and when Claude keeps your login in its folder,
neither do login variables such as `ANTHROPIC_API_KEY` or `CLAUDE_CODE_OAUTH_TOKEN`. Other variables still reach agents. A kitchen opened
with an endpoint set (`ANTHROPIC_BASE_URL` or `ANTHROPIC_CUSTOM_HEADERS`) takes it from the shell that starts it each time.

Before it starts a saved Claude agent, Kitchen asks `claude auth status` who is signed in, and refuses if that has changed:

| Code | Meaning |
| --- | --- |
| `binding_mismatch` | Someone else is signed in to the same folder, or the account's `launcher` or `config_dir` in `kitchen.json` changed. |
| `binding_unknown` | Claude doesn't say who is signed in, or the account's `identity` changed. |
| `not_signed_in` | Claude is signed out there. |

Nothing is started then, and the agent keeps its conversation and tickets. Sign in to the right account and open again,
or run `kitchen confirm-account NAME` to continue on the login that is there now. Kitchen keeps only a keyed hash of who
was signed in, and never opens a credentials file. Claude can't name who a token or API key signs in, so Kitchen can't
notice a change of those, unless a launcher's account has an `identity` in `kitchen.json`: any text that you change
whenever the login behind the launcher changes. For Codex, Kitchen checks the folder, not who is signed in there.

An agent saved by an older Kitchen has no saved login. It starts as before, `login_confirmed` in `kitchen status --full` is
`false` for it, and `kitchen confirm-account` saves one.

## Roster history

`kitchen status --full` includes a `lifecycle` array of committed roster changes. Each record has a UUID `id`, `at`
in Unix seconds, `kind` (`hired` or `clocked_out`), `agent`, `execution`, and `reason` (`hired`, `clocked_out`, or
`replaced`). A cook that `kitchen close` stopped is `clocked_out` too. Who asked for the change isn't recorded.

`execution` names the cook's launch at the time. Resuming or moving a cook starts a new one without a record, so pair a
hire with its departure by `agent` and order, not by `execution`.

The history is saved with the roster in `state.json`, so it includes cooks hired and gone between two status reads, and
a restarted supervisor returns the same IDs and times. `--since` returns only new records, and `--tickets` and
`--latest` return none.
A failed hire, a resume, and a `kitchen start-over` aren't hires. The history starts when a kitchen
first runs on a build that keeps it, and `kitchen close` deletes it with the rest of the kitchen.

## Code review

By default the sous reviews each chunk with a `reviewer` cook. To have it run the knightwatch CLI
instead, put `review = "knightwatch"` in `~/.kitchen/config.toml` (`$KITCHEN_HOME/config.toml`); `"cooks"` is the
default. It is read from that global file only, for every kitchen, when the sous launches. Reviewer cooks still review
specs. Kitchen doesn't install knightwatch: without it the sous says so and stops reviewing.

## Build from source

```sh
cargo build
just test
```

The binary is `target/debug/kitchen`. `just test` runs `cargo fmt --check`, `cargo clippy --all-targets --all-features -- -D warnings`, and `cargo test --all-features` (run them directly without `just`).
`cargo test --all-features -- --ignored` also runs the tests that need tmux.
To open a kitchen on this checkout's build, run `bin/kitchen open` in a scratch folder; every agent in that kitchen uses the same build.
CI runs the same checks as `just test` on Linux and macOS for every pull request.

## Security

See [SECURITY.md](SECURITY.md) for Kitchen's trust boundary and how to report vulnerabilities.

## License

Apache-2.0: see [LICENSE](LICENSE) and [NOTICE](NOTICE). Copyright 2026 The Plow Collective, Inc.
