#!/usr/bin/env bash
set -euo pipefail

usage() {
    cat <<'EOF'
Usage: ./install.sh [--no-link] [--allow-ssh] [--no-enable] | --portable [--no-link]
  Default: install, enable and start the default systemd user service.
  --allow-ssh   Allow paired SSH clients in this user unit (default: local only).
  --no-enable   Install the unit disabled and stopped, e.g. for on-demand use.
  --portable    Deploy binaries only; do not install or manage a user unit.
  --no-link     Keep ~/.local/bin untouched; use ~/.local/lib/reconsole/current/reconsole.
No option grants SSH cold-start permission or changes SSH or linger settings.
EOF
}

mode=enable
ssh=no
no_link=no
for option in "$@"; do
    case $option in
        --allow-ssh) ssh=yes ;;
        --no-link) no_link=yes ;;
        --no-enable|--portable)
            [[ $mode == enable ]] || { usage >&2; exit 2; }
            mode=${option#--} ;;
        -h|--help) usage; exit 0 ;;
        *) usage >&2; exit 2 ;;
    esac
done
if [[ $mode == portable && $ssh == yes ]]; then usage >&2; exit 2; fi
src=$(dirname -- "$(readlink -f -- "${BASH_SOURCE[0]}")")
action=install
source "$src/install-common.sh"

for file in "${files[@]}" "$template"; do
    [[ -f $src/$file && ! -L $src/$file ]] || die "Missing or unsafe package file: $file"
done
[[ -x $src/reconsole && -x $src/reconsole-pty ]] || die 'Extract the package with executable permissions.'
version=$("$src/reconsole" --version)
version=${version##* }
[[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+([-+][a-zA-Z0-9.+-]+)?$ ]] || die 'Invalid package version.'
if [[ $mode == portable ]]; then
    [[ $managed == no ]] || die 'A managed unit is installed. Use --no-enable or uninstall it first.'
else
    check_systemd
    if [[ $mode == enable ]] && ! systemd is-active --quiet "$instance"; then
        status=$("$src/reconsole" --service default service status --json)
        [[ $status == *'"running":false'* ]] || die 'Stop the standalone default manager before enabling the user service.'
    fi
fi

# Publish the CLI and its host as one generation. A running older manager or
# host can still use its own directory after the atomic current-link swap.
stage=$(mktemp -d "$base/.install.XXXXXXXX")
unit_tmp=
cleanup() {
    rm -rf -- "$stage"
    if [[ -n $unit_tmp ]]; then rm -f -- "$unit_tmp"; fi
}
trap cleanup EXIT
if [[ $mode != portable ]]; then
    unit_tmp=$(mktemp "$units/.reconsole.XXXXXXXX")
    if [[ $ssh == yes ]]; then
        sed '/^ExecStart=/s/$/ --allow-ssh/' "$src/$template" > "$unit_tmp"
    else
        cp -- "$src/$template" "$unit_tmp"
    fi
fi

# Reinstalling identical files must not invalidate a path-bound cold-start grant.
unchanged() {
    [[ -n $old ]] || return 1
    if [[ $mode != portable ]]; then
        [[ $managed == yes ]] && same_unit "$unit_tmp" "$unit" || return 1
    fi
    local before after
    before=$(cd -- "$old" && sha256sum -- "${files[@]}") || die 'Cannot read installed release.'
    after=$(cd -- "$src" && sha256sum -- "${files[@]}") || die 'Cannot read package.'
    [[ $before == "$after" ]]
}

if unchanged; then
    echo "ReConsole $version is already installed."
    start=start
else
    check_cold_start
    start=restart
    mkdir "$stage/payload"
    install -m 700 -- "$src/reconsole" "$src/reconsole-pty" "$src/uninstall.sh" "$stage/payload/"
    install -m 600 -- "$src/install-common.sh" "$src/LICENSE-MIT" "$src/LICENSE-APACHE" "$stage/payload/"
    if [[ -n $unit_tmp ]]; then cp -- "$unit_tmp" "$stage/payload/$template"; fi
    target=releases/$version.${stage##*.}
    ! exists "$base/$target" || die 'Release directory already exists.'
    mv -T -- "$stage/payload" "$base/$target"
    ln -s -- "$target" "$stage/current"
    mv -Tf -- "$stage/current" "$base/current"
    if [[ -n $old ]]; then
        echo "Previous release retained at $old. Re-authorize SSH on-demand explicitly if needed."
    fi
fi
if [[ $no_link == no ]] && ! exists "$bin"; then ln -s -- "$link" "$bin"; fi
if [[ $mode != portable ]]; then
    mv -Tf -- "$unit_tmp" "$unit"
    unit_tmp=
    systemd daemon-reload
    [[ $(systemd show -p FragmentPath "$instance") == "FragmentPath=$unit" ]] || die "Unexpected systemd unit for $instance"
    if [[ $mode == enable ]]; then
        systemd enable "$instance"
        systemd "$start" "$instance"
        for i in {1..50}; do
            status=$("$bin" --service default service status --json)
            [[ $status != *'"running":true'* ]] || break
            sleep 0.1
        done
        [[ $status == *'"running":true'* ]] || die "Manager not ready; inspect systemctl --user status $instance"
    else
        systemd disable "$instance"
        systemd stop "$instance"
    fi
fi
printf 'Installed %s\nUninstall with %s/current/uninstall.sh\n' "$bin" "$base"
