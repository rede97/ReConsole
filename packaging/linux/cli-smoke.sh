#!/usr/bin/env bash
# Usage: bash cli-smoke.sh [--single] /path/to/reconsole [portable-installer-dir]
set -euo pipefail

if [[ $1 == --single ]]; then
    shift
    service=single
    host=$1
    [[ ! -e ${1%/*}/reconsole-pty ]]
else
    service=release
    host=$(dirname "$(readlink -f "$1")")/reconsole-pty
fi
cli=$1
rc() { "$cli" --service "$service" "$@"; }
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT

wait_for_marker() {
    for i in {1..50}; do
        if [[ -s $work/$1 ]]; then return 0; fi
        sleep 0.1
    done
    echo "Shell did not write $1" >&2
    return 1
}

rc service start
rc run -d --no-recent --name work -w "$work" -- /bin/sh -c 'echo "$PPID $$" > started; exec /bin/sh'
wait_for_marker started
read -r host_pid shell_pid < "$work/started"
rc service stop
[[ $(rc service status --json) == *'"running":false'* ]]
[[ /proc/$host_pid/exe -ef $host ]]
kill -0 "$shell_pid"
if [[ $# == 2 ]]; then
    "$2/install.sh" --portable
    if "$2/uninstall.sh"; then echo 'Removed an active installation' >&2; exit 1; fi
fi
rc service start
test "$(rc ps -q)" = work
# Keep stdin open until the original shell writes both PIDs in its working directory.
{ echo 'echo "$PPID $$" > attached'; wait_for_marker attached; } | rc attach work
[[ $(<"$work/attached") == "$host_pid $shell_pid" ]]
rc stop work
for i in {1..50}; do [[ -n $(rc ps -q) ]] || break; sleep 0.1; done
rc rm work
test "$(rc ps -a --json)" = '[]'
rc service stop
