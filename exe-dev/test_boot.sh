#!/bin/sh
# sh exe-dev/test_boot.sh IMAGE: starts IMAGE's start.sh as the exe.dev VM does, as root, under a /dev with no
# /dev/fd (the VM's devtmpfs has none) and with its output on a pipe nobody reads. Without PLOW_API_BASE it stops
# right after logging; this passes when ~/start.log shows the boot and the missing variable.
set -eu
image=$1
log=$(docker run --rm --user root --entrypoint /bin/bash "$image" -c \
  'rm /dev/fd; /opt/kitchen-exe/start.sh | true; cat /home/kitchen/start.log')
printf '%s\n' "$log"
case $log in
  *"start.sh: boot"*PLOW_API_BASE*) echo "OK: start.sh logged its boot to ~/start.log" ;;
  *) echo "FAIL: start.sh did not log its boot to ~/start.log" >&2; exit 1 ;;
esac
