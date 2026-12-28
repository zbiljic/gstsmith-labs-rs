#!/usr/bin/env bash
# Show where a program crashed in a CI job on Linux.
#
#   crash-dumps.sh enable PID   let PID and what it starts later dump core
#   crash-dumps.sh show         print the stack traces of the dumps
set -euo pipefail

dir=/tmp/crash-dumps

case "${1:-}" in
enable)
  mkdir -p "$dir"
  # %E is the program's path, with ! for /.
  sudo sysctl -w "kernel.core_pattern=$dir/%p%E"
  sudo prlimit --pid "$2" --core=unlimited:unlimited
  ;;
show)
  shopt -s nullglob
  dumps=("$dir"/*)
  if [ ${#dumps[@]} -eq 0 ]; then
    echo "No crash dumps found."
    exit 0
  fi
  ls -l "$dir"
  sudo apt-get install -y --no-install-recommends gdb >/dev/null
  for dump in "${dumps[@]:0:3}"; do
    program=/${dump#*!}
    program=${program//!//}
    echo "== $program"
    timeout -k 10 120 gdb -q -batch -iex 'set debuginfod enabled off' \
      -ex 'echo == crashed thread\n' -ex 'bt 60' \
      -ex 'echo == all threads\n' -ex 'thread apply all bt 30' \
      "$program" "$dump" 2>&1 | grep -v '^\[New LWP' || true
  done
  ;;
*)
  echo "usage: $0 enable PID | show" >&2
  exit 2
  ;;
esac
