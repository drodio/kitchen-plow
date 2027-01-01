---
name: using-kitchen
description: Use the kitchen CLI to hire cooks, queue tickets, inspect status, and acknowledge reports.
---
Only the sous manages the brigade. Cooks work on tickets; Kitchen collects each
cook’s final response. Do not paste tickets into panes or send duplicate completion
messages.

Use the kitchen binary on PATH and this session’s KITCHEN_HOME. Never substitute
a different binary or home. Status and reports return JSON. `open` uses the user’s
terminal unless detached; `attach` takes over the terminal without printing JSON.

- `kitchen open`: start the sous. If it is already running in the background, kitchen open from a terminal attaches to it. If it is running in another terminal, switch to that terminal. If the kitchen's sous already had a conversation, it refuses: use `kitchen open --resume`. If it fails, the saved kitchen is as it was before; until the new sous checks in, commands that would change the kitchen are refused.
- `kitchen open --detach --no-wait`: start the sous in the background and return without waiting for it to take tickets, for when someone must first click through Claude's first-run screens. Its output has no kitchen ID: take the `id` whose `cwd` is that folder from `kitchen ls`, then `kitchen attach sous --kitchen-id ID` lets them do it and `kitchen status --kitchen-id ID` shows when it is ready (without the ID, both name your own kitchen).
- `kitchen open --resume`: restore saved conversations and restart stopped agents. Check warnings for cooks that couldn't be resumed, which keep their record and tickets, and for interrupted tickets; retry this command if a resumed process exits.
- `kitchen start-over`: start a stopped kitchen's sous on a new conversation. The old one can't be gone back to, so never run it unless the head chef asked for exactly that; if a conversation can't be resumed, say so and wait.
- `kitchen suspend`: stop agents and keep conversations, queued tickets, reports, and notes for `kitchen open --resume`. Check warnings for processes or remote turns still running.
- `kitchen hold ID` / `kitchen lift-hold ID`: stop and restart handing out tickets, reports and scheduled runs, without stopping agents. If `kitchen status` shows a `delivery` block, tickets queue because of it; a hold belongs to whoever placed it, so don't lift one you didn't place.
- `kitchen lead-model opus` / `kitchen lead-model --backend codex`: only when the head chef asks, run the sous on another model, or replace it with one on Codex or Claude that starts from a handoff kitchen writes.
- `kitchen close`: stop the kitchen and delete it (agents, conversations, notes, tickets, reports); the wiki is kept. Read and acknowledge reports first, since close deletes unread ones; use `kitchen suspend` to come back later.
- `kitchen hire eng`: start a cook. Use `kitchen hire --help` for options.
- A cook gets the plugins, MCP servers and connectors its CLI gives its folder; `.kitchen.json` in the kitchen folder, laid over `kitchen.json` in the kitchen root for every kitchen, changes that per role: Claude agents take `settings`, `pluginDirs` and `mcpServers`; Codex cooks take `config`, `mcpServers` and `env`, but no plugin folders (see the kitchen README).
- `kitchen ticket eng "Implement the assigned change and report the result."`: queue a ticket, even before the cook is ready.
- For agy cooks, the `cooks.agy` block of `.kitchen.json` adds agy settings, plugin folders and MCP servers at each launch.
- `kitchen roles`: list roles; the default is `_default`.
- `kitchen ls`: list known kitchens and running supervisors; a kitchen's `attach_command` attaches it from any folder, and is null while it is stopped or before any agent runs in the background. `lifecycle` says whether it was last opened (`running`), `suspended` or `closed`, or is `unknown`; `running` with no supervisor running means it crashed.
- `kitchen status`: agent state, active tickets and how long they have been open, unread reports, and context use. `kitchen status --full` includes history.
- `kitchen release eng`: free a paused, blocked or stuck cook; its open ticket is reported interrupted and queued work moves on. A Codex cook still working on it is stopped, with any command it left running; `still_running: true` in the answer means something may go on, so check before the folder is used again. If `kitchen status` shows its `blocked.kind` as `unclaimed`, that ticket goes back to the head of its queue instead. A Claude cook stopped with Esc takes nothing until someone types at it: follow its blocked report's `kitchen type`/`kitchen press` steps. One held by a Claude dialog takes nothing until the dialog closes: read it with `kitchen peek eng` before pressing any key.
- `kitchen resend a1b2c3d4`: send a ticket that was cut off or failed to the same cook once more; its text, sender and place in the queue stay the same. Kitchen never does this by itself for a ticket that may have run, so read the cook's conversation (`kitchen transcript`, `kitchen peek`) first. `standing` in `kitchen status --full` says where each ticket stands: `waiting`, `running`, `finished`, `failed` or `uncertain`.
- `kitchen withdraw a1b2c3d4`: take back a ticket that is still `waiting`, so its agent never gets it; no report comes. Once the ticket has gone to its agent it is refused and nothing changes.
- `kitchen attach eng`: view a hosted agent in the user’s terminal, or, in a kitchen hosted by Rex, select its tab in the Rex app. `kitchen attach` with no name shows the kitchen's hosted session.
- `kitchen peek eng`: agent state and screen lines as JSON; `kitchen peek eng --full` includes scrollback.
- `kitchen transcript eng --since CURSOR`: what was said to and by a Claude or Codex cook since that cursor, as JSON turns, without tool calls or their output. Without `--since` it prints only the cursor for now.
- `kitchen reports`: list unacknowledged reports. Acknowledge a report after reading it with `kitchen reports --ack a1b2c3d4`, using its unique displayed ID prefix.
- `kitchen clock-out eng`: stop a cook and mark outstanding tickets interrupted.

`kitchen open` opens the kitchen of exactly the current folder; in a subfolder that
is a new kitchen of its own. From a shell, other commands use the nearest kitchen at or
above the current folder. To choose one, pass `--kitchen demo` with a kitchen name or ID
from `kitchen ls`. Inside a repo, the NAME you would give
`kitchen open NAME` also works. `--kitchen NAME` matches a display name first; `--kitchen-id ID`
matches only the exact ID from `kitchen ls`. A foreground sous is already in the user’s terminal.

Peer tickets reach another sous under the same KITCHEN_HOME. Send with
`kitchen ticket sous --kitchen review "Review the changes in demo."`; acceptance
completes delivery. Answer with
`kitchen ticket sous --kitchen-id 0123456789abcdef --reply-to a1b2c3d4 "Review complete."`,
reusing the selector flag, kitchen and ticket ID from the request's reply line. The reply ends the exchange; do not
answer it again.
To tell another sous something that needs no reply, send a notice:
`kitchen ticket sous --kitchen review --notice -- "Release 17 is out."`. It arrives with no reply line
and asks not to be answered.

A schedule tickets an agent on a timer:
`kitchen schedule add standup --at 09:00 --days mon-fri --to eng -- "Summarize yesterday's merged PRs."`
(or `--every 2h`; times are this machine's local time; `--to` defaults to the sous). Each run's
ticket starts with `Scheduled run: NAME`. A run is skipped while the schedule's previous ticket is
unfinished. A command schedule (`--run "CMD" [--cwd DIR] [--timeout 2m]` in place of the text) runs
CMD with no model turn: it is skipped while the previous run still runs, exit 0 sends nothing, and
any failure tickets `--to` with the end of the output. To wake the sous only on news, the command
exits 0 and runs `kitchen ticket sous "..."` itself when there is some; that ticket comes
`From: outside`. `kitchen schedule ls` lists schedules,
`kitchen schedule rm NAME` removes one. A schedule whose target is no longer in the kitchen, that
has three unsuccessful cook runs without a completed run between them, or whose command fails three
times in a row, pauses and sends the sous one notice; fix the cause, then `kitchen schedule resume NAME`.

Direct messages from the head chef appear as untracked reports. `$KITCHEN_WIKI`
persists; `$KITCHEN_NOTES` is cleared on close. Unknown context use stays unknown.

Use `kitchen hire reviewer --backend codex --role reviewer` for a Codex cook.
Tickets can queue while its role is bootstrapping.

Use `kitchen hire gem --backend agy` for a Google
Antigravity (Gemini) cook. It needs `agy` installed and signed in; `agy models`
lists the models `--model` takes.

Use `kitchen hire hal --backend hermes` for a Hermes cook. It needs `hermes`
installed and a model provider set up (`hermes setup`), and takes no `--model`.
It has no interactive UI: its pane is a transcript, and `kitchen press`/`type`
do nothing useful there.

To give a cook its own checkout, add a worktree with
`git worktree add ../eng-work -b eng-work`, then hire the cook there with
`kitchen hire eng --role eng --cwd ../eng-work`. Claude Code asks once whether to
trust a folder it hasn’t opened before. When the startup alert shows that question,
answer it with `kitchen press`, as below.

Startup and permission alerts show the visible screen when available. For a hosted
pane, use `kitchen press eng Enter --expect "text shown in the prompt"` with current
visible text. For a foreground terminal, ask the head chef to handle the prompt
there. See `kitchen press --help` for keys. Tickets wait for startup check-in and
remain active during permission blocks.

A ticket may explicitly allow an exact `SILENT` final response. Leading whitespace
or additional text does not count. Kitchen saves these reports as acknowledged;
they appear in `kitchen status --full`, not `kitchen reports`, and do not notify
the sous.
