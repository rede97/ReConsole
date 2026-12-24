#!/usr/bin/env bash
set -euo pipefail

if (( $# )); then
    echo 'Usage: ./uninstall.sh (keeps settings, devices, session records and previous versions)' >&2
    exit 2
fi
src=$(dirname -- "$(readlink -f -- "${BASH_SOURCE[0]}")")
action=uninstall
no_link=no
source "$src/install-common.sh"
if [[ $src == "$base"/releases/* && $src != "$old" ]]; then die 'Use the current release to uninstall.'; fi
[[ -e /proc/self/exe ]] || die 'Cannot check active sessions without /proc.'
if [[ $managed == yes ]]; then check_systemd; fi
check_cold_start

rc() { "$old/reconsole" --service default "$@"; }

# A stopped manager does not mean its hosts have exited. Check the actual
# executables as well, including other instances and older generations.
check_processes() {
    local exe path
    for exe in /proc/[0-9]*/exe; do
        [[ -O $exe && $exe != "/proc/$1/exe" ]] || continue
        path=$(readlink -- "$exe") || continue
        case $path in
            "$base"/releases/*/reconsole-pty|"$base"/releases/*/reconsole)
                die 'An installed host or another instance is still in use. Stop it before uninstalling.' ;;
        esac
    done
}

status=$(rc service status --json)
manager=
if [[ $status == *'"running":true'* ]]; then
    [[ $status =~ \"pid\":([0-9]+) ]] || die 'Missing manager PID.'
    manager=${BASH_REMATCH[1]}
    [[ $(readlink -- "/proc/$manager/exe") == "$base"/releases/*/reconsole ]] || die 'The default manager belongs to another installation.'
    sessions=$(rc ps -q)
    [[ -z $sessions ]] || die 'Active sessions found. Run reconsole ps and stop the programs before uninstalling.'
else
    [[ $status == *'"running":false'* ]] || die 'Cannot determine manager status.'
fi
check_processes "$manager"
if [[ -n $manager ]]; then rc service stop; fi
if [[ $managed == yes ]]; then
    systemd stop "$instance"
    systemd disable "$instance"
fi
check_processes ''
if [[ $managed == yes ]]; then
    rm -- "$unit"
    systemd daemon-reload
    rm -- "$old/$template"
fi
if [[ $no_link == no ]]; then rm -- "$bin"; fi
rm -- "$base/current"
for file in "${files[@]}"; do rm -- "$old/$file"; done
rmdir -- "$old"
if rmdir -- "$base/releases" 2>/dev/null; then
    rm -- "$base/.managed"
    rmdir -- "$base"
fi
echo 'ReConsole uninstalled. Kept user configuration, registrations and any previous releases.'
