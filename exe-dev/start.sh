#!/bin/sh
# exe.dev starts this as root at every boot; it runs the rest as the kitchen user.
set -eu
if [ "$(id -u)" = 0 ]; then exec runuser -u kitchen -- "$0" "$@"; fi
# Everything this script and its commands print goes to the exe.dev console and to ~/start.log on the box.
pipe=$(mktemp -u) && mkfifo "$pipe"
tee -a "$HOME/start.log" <"$pipe" &
exec >"$pipe" 2>&1
rm "$pipe"
echo "$(date -u +%FT%TZ) start.sh: boot"
: "${PLOW_API_BASE:?missing: launch this image from Plow, which sets PLOW_API_BASE to the Plow proxy of the VM}"
mkdir -p "$HOME/work" && cd "$HOME/work"

# Cook defaults (plow's MCP server and three plugins off), which kitchen 28 and later apply at each Claude launch.
# Copied only when absent, so the owner's own file wins.
[ -e .kitchen.json ] || cp /opt/kitchen-exe/kitchen.json .kitchen.json

# plow's plugin, which brings plow's MCP server, for ~/work only: the sous here is the session that receives the
# agent's chats. The install also removes a separate plow server an older plow registered, so the sous has one.
# Cooks work in other folders, where a user-wide install would have each of them receive every chat too.
# Every boot, so Claude's cached copy of the plugin matches the plow this image installed.
plow install claude --scope local >/dev/null

# Reports Claude's sign-in to the owner's Plow setup page now and whenever Claude is logged out.
# It exits only when Plow refuses its reports, and then this script ends with its status.
python3 /opt/kitchen-exe/login-watch.py >>"$HOME/login-watch.log" 2>&1 &
watch=$!

# Once Claude is logged in, open the kitchen. A reboot resumes the sous and cooks saved for ~/work; only a boot
# with no kitchen saved for it starts a new one. A failed open is logged and tried again, waiting 5 s, then twice
# as long each time up to 5 min, until a kitchen is up: the box has nothing else to answer the owner's chats.
open_kitchen() {
  kitchens=$(kitchen ls) || return
  saved=$(printf %s "$kitchens" | python3 -c 'import json, os, sys
print(any(k["cwd"] == os.getcwd() for k in json.load(sys.stdin)["kitchens"]))') || return
  if [ "$saved" = True ]; then kitchen open --resume --detach; else kitchen open --detach; fi
}
until claude auth status 2>/dev/null | grep -q '"loggedIn": true'; do
  kill -0 "$watch" 2>/dev/null || { wait "$watch"; exit; }
  sleep 5
done
delay=5
until open_kitchen; do
  status=$?
  echo "$(date -u +%FT%TZ) start.sh: ERROR: the kitchen did not open (exit $status); trying again in ${delay}s"
  sleep "$delay"
  delay=$((delay * 2 > 300 ? 300 : delay * 2))
done
echo "$(date -u +%FT%TZ) start.sh: kitchen open"
wait "$watch"
