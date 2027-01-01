# Security

## Report a vulnerability

Please report security problems privately, not in a public issue. On GitHub,
open this repository's **Security** tab and choose **Report a vulnerability**.
If private vulnerability reporting is not enabled yet, open a minimal public
issue asking a maintainer to get in touch, without sharing details.

Include:

- the output of `kitchen --version` and your OS;
- what you did, what happened, and what you expected.

Don't include real passwords, API keys, tokens, or private transcripts.
Security fixes ship in the latest release; older releases are not patched.

## Trust boundary

- **Local user permissions.** Kitchen runs each agent as the local user who
  opened the kitchen, with that user's filesystem and process permissions. It
  is not a sandbox against the local user or processes running as that user.
  Setting `permissions = "yolo"` turns off agents' permission checks. Hermes
  cooks have nobody to ask, so in the default mode kitchen refuses every
  permission request a Hermes agent makes; with `yolo` it allows each once.
- **Global agent config and accounts.** Kitchen does not edit your global
  agent configuration, but agents still load your global Claude Code or `agy`
  config, MCP servers, and plugins and act with your accounts. Codex cooks
  share your `~/.codex` app-server. Cooks get the same project `.mcp.json`
  servers, plugins and claude.ai connectors as the sous unless the kitchen
  folder's `.kitchen.json` or the kitchen root's `kitchen.json` takes them
  away. What the root's `kitchen.json` adds, every kitchen's agents get.
- **Cross-process and cross-kitchen reach.** Any process running as the local
  user can ticket a sous, and agents can ticket another kitchen's sous under
  the same `KITCHEN_HOME`. Cooks can read every kitchen's notes and their
  repository's other worktrees.
- **Release verification.** `kitchen update` verifies a minisign signature
  over `SHA256SUMS` before replacing the binary. The `curl | sh` installer
  only checks `SHA256SUMS` downloaded from the same release server.
