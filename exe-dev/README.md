# Kitchen on exe.dev

An exe.dev box that runs Kitchen and talks to its owner in iMessage through Plow. Plow launches it; the owner logs
Claude in on one Plow setup page, with their own Claude plan. No other setup.

## Deploy

Text "Let's cook" to Plow's main number (a straight or curly apostrophe both work) to start a kitchen. Plow
launches this image, pinned by digest (`ghcr.io/plow-pbc/kitchen@sha256:...`); `POST /v1/agents` with the image
does the same. Plow makes the VM with `PLOW_API_BASE`, the VM's Plow proxy, which puts the
agent's credential on every call: no token or phone number is ever on the box.

Plow texts the owner a link to the agent's setup page. There the owner taps the Claude login link the box reported,
approves, and pastes the code it shows into the page; the page shows when Claude is connected. From then on, the sous
answers the owner's texts.

## What runs on the box

At every boot `start.sh` (as the `kitchen` user) starts `login-watch.py` (log: `~/login-watch.log`), then runs
`plow install claude --scope local` in `~/work`, so plow's plugin, which declares plow's MCP server
(`plugin:plow:plow`), loads only for sessions there; the install also removes a `plow` server an older plow
registered separately. Once Claude is logged in, it opens the kitchen in `~/work` (`kitchen open --resume` once a
kitchen is saved there). A failed install or open is logged and tried again, after 5 s and then twice as long each
time, up to every 5 min. Everything `start.sh` prints goes to `~/start.log`, ending with the status it exited
with; a missing `PLOW_API_BASE` ends it at once. The sous, the first session in `~/work`, receives each of the agent's chat messages as a `<plow-message>`
prompt; `~/work/CLAUDE.md` tells it to answer with plow's `send_message`.

If `~/work/.kitchen.json` doesn't exist, `start.sh` copies the image's `kitchen.json` there; an existing file is
never overwritten and takes precedence. Kitchen 28 and later apply it at each Claude launch: it turns the plow,
switchboard and you-should-know plugins off for Claude cooks and denies plow's MCP server by both its plugin name
and the name `plow` an older plow registered it under, so only the sous receives chats. It also lets the sous run
`plow-ssh-link` without stopping for approval: when the owner asks for SSH access, that script asks Plow
(`POST $PLOW_API_BASE/v1/agents/me/ssh/notify`) to text the owner a link to add their SSH key.

`login-watch.py` checks every 15 s with no model call, so no tokens: `claude auth status`, and Anthropic's profile
call with the saved token. On a logout or a 401 it reports each sign-in step to the setup page by
`PUT $PLOW_API_BASE/v1/agents/me/setup` (`{"claude": {"state", "login_url", "secret_code"}}`, each replacing the last):
`signed_out`; `awaiting_code` with the Claude link from `claude auth login` and the code of a one-time secret link
(`POST $PLOW_API_BASE/v1/connectors/secret/connect-code`), whose `fetch` it polls every 5 s; `checking` once the
pasted code is typed into Claude (never texted or logged); then `connected`. Beside the poll, from the first
`awaiting_code` until the sign-in ends, it asks Plow to text the owner the page's link
(`POST $PLOW_API_BASE/v1/agents/me/setup/notify`), one request at a time, until a 204 or 429; a 502 or no answer is
asked again 5 s later. An expired or spent secret link, or a 410 to its report, gets a new link; a code that doesn't
log in gets a new Claude link too. After 5 such codes it reports `failed`, and after 24 hours with no code it gives up;
the next check starts over with `signed_out`. The first check that finds Claude logged in with no sign-in reporting it
reports `connected`, which covers a last report lost to a reboot. A report that can't reach Plow or gets 503 is sent
again every 5 s. Any other refusal is logged by its status alone and stops the watcher with a nonzero exit, and
`start.sh` ends with that status: the box needs Plow's setup routes.

## Test

1. Text "Let's cook" to Plow's main number. Open the setup link Plow texts, approve the Claude link, paste the code
   on the page. `ssh NAME.exe.xyz tail login-watch.log` shows `logged in`.
2. Text the line a question. The sous answers in iMessage. `ssh -t NAME.exe.xyz kitchen attach` shows the sous.
3. Log out on purpose: `ssh NAME.exe.xyz claude auth logout`. Within 15 s Plow texts the setup link again (unless it
   did in the last 10 minutes) and the page shows a new Claude link. Approve it and paste the code. The sous answers
   again.
4. Unit test: `python3 exe-dev/test_login_watch.py`.

## Image

`.github/workflows/exe-dev-image.yml` pushes `ghcr.io/plow-pbc/kitchen:latest` from main and `:pr-N` from this
repo's PRs. Claude Code comes from its own installer and updates itself. `kitchen` (its latest release, not this
commit's build), `plow` and the `latch` client (no host, no login) are each the latest release when the image is
built, from their own installers; all four installer scripts (Claude, kitchen, plow and latch) are pinned by checksum. A local build
can reuse Docker's cached layer and keep old versions: `docker build --no-cache -f exe-dev/Dockerfile .` refreshes
them.
On the VM, latch's first command signs in as the agent with no `latch login`; there is no default host, so each
command that runs on a host (such as `browser` or `exec`) names one with `--host NAME`, and browser use prefers
`--engine chrome` on the host. Account-wide commands such as `latch status` need no host.
