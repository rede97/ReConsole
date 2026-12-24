# Shared by install.sh and uninstall.sh. Never source data from an installation.
umask 077
export LC_ALL=C

die() {
    echo "ReConsole: $*" >&2
    exit 1
}

[[ $EUID == "$UID" && $UID != 0 ]] || die 'Run as your regular login user, without sudo.'
[[ ${HOME:-} == /* && $HOME != / && $HOME != *[[:cntrl:]]* && $(readlink -e -- "$HOME") == "$HOME" ]] || die 'Expected an absolute, canonical HOME.'
files=(reconsole reconsole-pty uninstall.sh install-common.sh LICENSE-MIT LICENSE-APACHE)
base=$HOME/.local/lib/reconsole
bin=$HOME/.local/bin/reconsole
link=../lib/reconsole/current/reconsole
template=reconsole@.service
instance=reconsole@default.service
units=$HOME/.config/systemd/user
unit=$units/$template

exists() { [[ -e $1 || -L $1 ]]; }

owned() {
    local mode
    [[ ! -L $1 && -O $1 ]] || die "Not a user-owned, non-symlink path: $1"
    mode=$(stat -c %a -- "$1")
    (( (8#$mode & 022) == 0 )) || die "Group/world writable: $1"
}

directory() {
    if ! exists "$1" && [[ $action == install ]]; then mkdir -- "$1"; fi
    owned "$1"
    [[ -d $1 ]] || die "Not a directory: $1"
}

# Create/check one component at a time. Never adopt an existing application
# directory, arbitrary symlink, CLI, or systemd unit as installer-owned.
for path in "$HOME" "$HOME/.local" "$HOME/.local/lib"; do
    directory "$path"
done
if ! exists "$base" && [[ $action == install ]]; then
    marker='ReConsole installer v1'
    if [[ $no_link == yes ]]; then
        marker+=' no-link'
    else
        directory "$HOME/.local/bin"
        ! exists "$bin" || die "Refusing to replace $bin. Use --no-link to leave it untouched."
    fi
    mkdir -- "$base"
    printf '%s\n' "$marker" > "$base/.managed"
fi
directory "$base"
exec 9< "$base"
flock -n 9 || die 'Another installation or removal is in progress.'
owned "$base/.managed"
[[ -f $base/.managed ]] || die "Unmanaged directory: $base"
case $(<"$base/.managed") in
    'ReConsole installer v1')
        [[ $no_link == no ]] || die 'This installation manages the CLI link. Omit --no-link.'
        directory "$HOME/.local/bin" ;;
    'ReConsole installer v1 no-link')
        no_link=yes
        bin=$base/current/reconsole ;;
    *) die "Unmanaged directory: $base" ;;
esac
directory "$base/releases"

old=
managed=no
if exists "$base/current"; then
    target=$(readlink -- "$base/current") || die 'Invalid current release link.'
    [[ $target =~ ^releases/[0-9]+\.[0-9]+\.[0-9]+([-+][a-zA-Z0-9.+-]+)?\.[[:alnum:]]{8}$ ]] || die 'Invalid release path.'
    old=$base/$target
    directory "$old"
    [[ $base/current -ef $old ]] || die 'Invalid current release.'
    for file in "${files[@]}"; do
        owned "$old/$file"
        [[ -f $old/$file ]] || die "Invalid installed file: $file"
    done
    if exists "$old/$template"; then managed=yes; fi
fi
if [[ $action == uninstall && -z $old ]]; then die 'No current release installed.'; fi
if [[ $no_link == no ]]; then
    if exists "$bin"; then
        [[ -n $old && -L $bin && $(readlink -- "$bin") == "$link" && $bin -ef $old/reconsole ]] || die "Refusing to replace $bin"
    elif [[ $action == uninstall ]]; then
        die "Missing installation link: $bin"
    fi
fi

check_cold_start() {
    local policy
    [[ -n $old && -e "$HOME/.reconsole/services/service-default/ssh-launch.json" ]] || return 0
    policy=$("$old/reconsole" --service default service ssh-status --json)
    [[ $policy == *'"ssh_on_demand":false'* ]] || die 'Run reconsole service ssh-disable before switching or removing the authorized release.'
}

systemd() { systemctl --user "$@"; }

same_unit() {
    local first second
    first=$(sha256sum < "$1") || return 1
    second=$(sha256sum < "$2") || return 1
    [[ $first == "$second" ]]
}

check_systemd() {
    local path fragment
    [[ $(getent passwd "$UID" | cut -d: -f6) == "$HOME" ]] || die 'The user unit requires HOME to match the account home.'
    [[ ${XDG_CONFIG_HOME:-$HOME/.config} == "$HOME/.config" ]] || die 'Nonstandard XDG_CONFIG_HOME; use --portable.'
    systemd show-environment >/dev/null || die 'No systemd user manager. Use install.sh --portable for binaries only.'
    # Some systemd versions return a nonzero status for a not-yet-installed unit.
    if fragment=$(systemd show -p FragmentPath "$instance") && [[ -n $fragment && $fragment != 'FragmentPath=' ]]; then
        [[ $managed == yes && $fragment == "FragmentPath=$unit" ]] || die "Unexpected systemd unit for $instance"
    fi
    for path in "$HOME/.config" "$HOME/.config/systemd" "$units"; do directory "$path"; done
    if [[ $managed == yes ]]; then
        owned "$old/$template"
        owned "$unit"
        [[ -f $unit && -f $old/$template ]] && same_unit "$unit" "$old/$template" || die "Modified or missing unit: $unit"
    elif exists "$unit" || exists "$units/default.target.wants/$instance"; then
        die "Refusing to replace an existing $template installation."
    fi
    if exists "$units/$instance"; then die "Refusing to replace $units/$instance"; fi
    if exists "$units/default.target.wants"; then
        directory "$units/default.target.wants"
        path=$units/default.target.wants/$instance
        if exists "$path"; then
            [[ -L $path && $path -ef $unit ]] || die "Refusing to modify $path"
        fi
    fi
}
