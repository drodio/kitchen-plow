#!/bin/sh
# sh exe-dev/test_boot.sh IMAGE: boots IMAGE's Cmd as the exe.dev VM does, as root under a /dev with no /dev/fd
# entries (the VM's devtmpfs has none; an empty tmpfs stands in for it here). Without PLOW_API_BASE start.sh stops
# right after logging; this passes when ~/start.log shows the boot and the missing variable.
set -eu
image=$1
box=$(docker create --user root --mount type=tmpfs,dst=/dev/fd "$image")
docker start -a "$box" || true
log=$(docker cp "$box:/home/kitchen/start.log" - | tar -xO)
docker rm "$box" >/dev/null
printf '%s\n' "$log"
case $log in
  *"start.sh: boot"*PLOW_API_BASE*) echo "OK: start.sh logged its boot to ~/start.log" ;;
  *) echo "FAIL: start.sh did not log its boot to ~/start.log" >&2; exit 1 ;;
esac
