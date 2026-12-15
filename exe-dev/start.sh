#!/bin/bash
# exe.dev starts this as root at every boot; it runs the rest as the kitchen user.
set -eu
if [ "$(id -u)" = 0 ]; then exec runuser -u kitchen -- "$0" "$@"; fi
# Everything this script and its commands print goes to ~/start.log on the box, ending with how it exited. A plain
# redirect: the VM's /dev has no /dev/fd for a process substitution, and no one reads the console.
exec >>"$HOME/start.log" 2>&1
log() { echo "$(date -u +%FT%TZ) start.sh: $*"; }
trap 'status=$?; log "exited with status $status"; exit "$status"' EXIT
log boot
[ -n "${PLOW_API_BASE:-}" ] || {
  log "ERROR: PLOW_API_BASE is missing: launch this image from Plow, which sets it to the Plow proxy of the VM"
  exit 1
}
mkdir -p "$HOME/work" && cd "$HOME/work"

# Cook defaults (plow's MCP server and three plugins off), which kitchen 28 and later apply at each Claude launch.
# Copied only when absent, so the owner's own file wins.
[ -e .kitchen.json ] || cp /opt/kitchen-exe/kitchen.json .kitchen.json

# Reports Claude's sign-in to the owner's Plow setup page now and whenever Claude is logged out, so the owner hears
# from the box even while a later step is failing. It exits only when Plow refuses its reports, and then this
# script ends with its status.
python3 /opt/kitchen-exe/login-watch.py >>"$HOME/login-watch.log" 2>&1 &
watch=$!
watching() { kill -0 "$watch" 2>/dev/null || { wait "$watch"; exit; }; }
# Runs a step until it succeeds, logging each failure and waiting 5 s, then twice as long each time up to 5 min:
# the box has nothing else to answer the owner's chats.
retry() {
  delay=5
  until "$@"; do
    status=$?
    log "ERROR: $1 failed (exit $status); trying again in ${delay}s"
    watching
    sleep "$delay"
    delay=$((delay * 2 > 300 ? 300 : delay * 2))
  done
}

# plow's plugin, which brings plow's MCP server, for ~/work only: the sous here is the session that receives the
# agent's chats. The install also removes a separate plow server an older plow registered, so the sous has one.
# Cooks work in other folders, where a user-wide install would have each of them receive every chat too.
# Every boot, so Claude's cached copy of the plugin matches the plow this image installed.
install_plow() { plow install claude --scope local >/dev/null; }
retry install_plow

# Once Claude is logged in, open the kitchen. A reboot resumes the sous and cooks saved for ~/work; only a boot
# with no kitchen saved for it starts a new one.
open_kitchen() {
  kitchens=$(kitchen ls) || return
  saved=$(printf %s "$kitchens" | python3 -c 'import json, os, sys
print(any(k["cwd"] == os.getcwd() for k in json.load(sys.stdin)["kitchens"]))') || return
  if [ "$saved" = True ]; then kitchen open --resume --detach; else kitchen open --detach; fi
}
until claude auth status 2>/dev/null | grep -q '"loggedIn": true'; do
  watching
  sleep 5
done
retry open_kitchen
log "kitchen open"
wait "$watch"
