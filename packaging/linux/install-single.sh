#!/usr/bin/env bash
# Standalone: no checkout, systemd, or running manager required.
set -euo pipefail
umask 077
export LC_ALL=C

die() { printf 'ReConsole: %s\n' "$*" >&2; exit 1; }
usage() {
    cat <<'EOF'
Usage: bash install-single.sh [--version vX.Y.Z | --from-dir DIR] [--replace]
Install the latest Linux release in ~/.local/bin/reconsole as your login user.
  --version    Download a specific release from github.com/rede97/ReConsole.
  --from-dir   Instead use a trusted directory with SHA256SUMS and the matching
               reconsole-linux-x64-single or reconsole-linux-arm64-single.
  --replace    Back up and replace a different user-owned regular file.
Configure PATH for the account's Bash, Zsh, Fish or POSIX login shell.
No manager is started, stopped or registered for startup.
EOF
}

version=
source_dir=
replace=no
while (( $# )); do
    case $1 in
        --version|--from-dir)
            [[ -z $version && -z $source_dir && -n ${2:-} ]] || die 'Specify one release version or local directory.'
            if [[ $1 == --version ]]; then
                [[ $2 =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]] || die 'Expected --version vX.Y.Z.'
                version=$2
            else
                [[ -d $2 && ! -L $2 ]] || die 'Expected --from-dir DIR (not a symlink).'
                source_dir=$2
            fi
            shift ;;
        --replace) replace=yes ;;
        -h|--help) usage; exit 0 ;;
        *) usage >&2; exit 2 ;;
    esac
    shift
done

[[ $UID != 0 && $UID == "$EUID" ]] || die 'Run as your regular login user, without sudo.'
[[ $(uname -s) == Linux ]] || die 'This installer requires Linux.'
case $(uname -m) in
    x86_64) arch=x64; machine=3e00 ;;
    aarch64|arm64) arch=arm64; machine=b700 ;;
    *) die 'Expected Linux x86_64 or aarch64.' ;;
esac
asset=reconsole-linux-$arch-single
[[ ${HOME:-} == /* && $HOME != / && $HOME != *:* && $HOME != *[[:cntrl:]]* && $(readlink -e -- "$HOME") == "$HOME" ]] || die 'Expected an absolute, canonical HOME suitable for PATH.'

exists() { [[ -e $1 || -L $1 ]]; }

# Some distributions use umask 002 and a private primary group per user.
# Do not chmod existing directories or put a shared writable directory on PATH.
private_group() {
    local gid name group
    gid=$(id -g) || return 1
    [[ $(stat -c %g -- "$1") == "$gid" ]] || return 1
    name=$(id -un) || return 1
    group=$(getent group "$gid") || return 1
    [[ ${group%%:*} == "$name" && ( -z ${group##*:} || ${group##*:} == "$name" ) ]] || return 1
    getent passwd | awk -F: -v gid="$gid" -v uid="$UID" '$4 == gid { if ($3 != uid) exit 1; found=1 } END { if (!found) exit 1 }'
}

owned() {
    local mode
    [[ ! -L $1 && -O $1 ]] || die "Not a user-owned, non-symlink path: $1"
    mode=$(stat -c %a -- "$1")
    (( (8#$mode & 002) == 0 )) || die "World writable: $1"
    (( (8#$mode & 020) == 0 )) || private_group "$1" || die "Shared group writable: $1"
}

regular() {
    owned "$1"
    [[ -f $1 && $(stat -c %h -- "$1") == 1 ]] || die "Expected a regular file without other links: $1"
}

bin=$HOME/.local/bin
exe=$bin/reconsole
for path in "$HOME" "$HOME/.local" "$bin"; do
    if ! exists "$path"; then mkdir -- "$path"; fi
    owned "$path"
    [[ -d $path ]] || die "Not a directory: $path"
done
exec 9< "$bin"
flock -n 9 || die 'Another installation is in progress.'
if exists "$exe"; then regular "$exe"; fi

stage=$(mktemp -d "$bin/.reconsole-install.XXXXXXXX")
profiles=
cleanup() {
    rm -rf -- "$stage"
    if [[ -n $profiles ]]; then rm -rf -- "$profiles"; fi
}
trap cleanup EXIT

fetch() {
    local url=https://github.com/rede97/ReConsole/releases
    if [[ -n $source_dir ]]; then
        [[ -f $source_dir/$1 && ! -L $source_dir/$1 ]] || die "Missing or unsafe local file: $1"
        cp -- "$source_dir/$1" "$2"
    else
        if [[ -n $version ]]; then url+=/download/$version; else url+=/latest/download; fi
        curl -q --fail --silent --show-error --location --proto '=https' --proto-redir '=https' \
            --connect-timeout 15 --max-time 300 --output "$2" "$url/$1"
    fi
}

# Only check the selected filename. Never let a manifest name other local paths.
fetch SHA256SUMS "$stage/SHA256SUMS"
expected=
while read -r digest name || [[ -n $name ]]; do
    name=${name%$'\r'}
    [[ $name == "$asset" || $name == "*$asset" ]] || continue
    [[ -z $expected && $digest =~ ^[[:xdigit:]]{64}$ ]] || die "Invalid or duplicate checksum for $asset."
    expected=$digest
done < "$stage/SHA256SUMS"
[[ -n $expected ]] || die "Missing SHA256SUMS entry for $asset."
fetch "$asset" "$stage/reconsole"
(cd -- "$stage" && printf '%s  reconsole\n' "$expected" | sha256sum -c -) || die "Checksum mismatch for $asset."

# ELF64, little endian, System V or Linux ABI, ET_EXEC or PIE, native e_machine.
header=$(od -An -v -tx1 -N64 "$stage/reconsole")
header=${header//[[:space:]]/}
[[ ${#header} == 128 && $header == 7f454c460201010[03]* && ${header:32:4} == 0[23]00 && ${header:36:4} == "$machine" ]] || die "Expected a Linux $arch executable."
chmod 700 -- "$stage/reconsole"
reported=$("$stage/reconsole" --version) || die 'Cannot execute this release. Check glibc and mount permissions.'
[[ $reported =~ ^reconsole\ ([0-9]+\.[0-9]+\.[0-9]+([-+][a-zA-Z0-9.+-]+)?)$ ]] || die 'Invalid ReConsole version.'
[[ -z $version || $version == "v${BASH_REMATCH[1]}" ]] || die "Requested $version but received $reported."
if ! "$stage/reconsole" clients --help >/dev/null 2>&1; then
    printf 'Warning: %s lacks automatic SSH access. Install a newer build before connecting over SSH.\n' "$reported" >&2
fi

change=new
if exists "$exe"; then
    regular "$exe"
    if [[ -x $exe ]] && cmp -s -- "$stage/reconsole" "$exe"; then
        change=none
    else
        [[ $replace == yes ]] || die "Refusing to overwrite $exe. Use --replace to back it up and upgrade."
        change=upgrade
    fi
fi

# Stage shell files before publishing the binary. Do not source user files
# from the installer, or print anything during a noninteractive SSH request.
profiles=$(mktemp -d "$HOME/.reconsole-path.XXXXXXXX")
startup_files=()
prepare_profile() {
    local file=$1 tmp=$profiles/${#startup_files[@]} block_size
    block_size=$(stat -c %s -- "$stage/path")
    if exists "$file"; then
        regular "$file"
        if cmp -s -n "$block_size" -- "$stage/path" "$file"; then return; fi
        if grep -Fq '# >>> ReConsole PATH >>>' "$file"; then die "Modified ReConsole PATH block in $file. Move it intact to the top or remove it first."; fi
        cat -- "$stage/path" "$file" > "$tmp"
        cp --attributes-only --preserve=mode,ownership -- "$file" "$tmp"
    else
        cp -- "$stage/path" "$tmp"
    fi
    startup_files+=("$file")
}

account=$(getent passwd "$UID") || die 'Cannot identify your login shell.'
cat > "$stage/path" <<'EOF'
# >>> ReConsole PATH >>>
case ":${PATH-}:" in
    *":$HOME/.local/bin:"*) ;;
    *) export PATH="$HOME/.local/bin${PATH:+:$PATH}" ;;
esac
# <<< ReConsole PATH <<<
EOF
case ${account##*:} in
    */bash)
        # Must precede the early return in a typical noninteractive SSH .bashrc.
        prepare_profile "$HOME/.bashrc"
        # Bash reads only the first applicable login profile.
        for profile in bash_profile bash_login profile; do
            if exists "$HOME/.$profile"; then break; fi
        done
        prepare_profile "$HOME/.$profile"
        ;;
    */zsh)
        zdir=${ZDOTDIR:-$HOME}
        [[ $zdir == "$HOME" || $zdir == "$HOME/"* ]] && [[ $(readlink -e -- "$zdir") == "$zdir" ]] ||
            die 'Expected ZDOTDIR inside your home.'
        owned "$zdir"
        prepare_profile "$zdir/.zshenv"
        ;;
    */fish)
        config=${XDG_CONFIG_HOME:-$HOME/.config}
        [[ $config == "$HOME/"* && $(readlink -m -- "$config") == "$config" ]] ||
            die 'Expected XDG_CONFIG_HOME inside your home.'
        for dir in "$config" "$config/fish" "$config/fish/conf.d"; do
            if ! exists "$dir"; then mkdir -- "$dir"; fi
            owned "$dir"
        done
        cat > "$stage/path" <<'EOF'
# >>> ReConsole PATH >>>
if not contains -- "$HOME/.local/bin" $PATH
    set -gx PATH "$HOME/.local/bin" $PATH
end
# <<< ReConsole PATH <<<
EOF
        prepare_profile "$config/fish/conf.d/reconsole.fish"
        ;;
    */sh|*/dash|*/ksh|*/ash)
        prepare_profile "$HOME/.profile"
        printf 'This shell may not read .profile for noninteractive SSH. Verify command -v reconsole over SSH.\n' >&2
        ;;
    *) die "Unsupported login shell: ${account##*:}. Configure PATH for this shell before manual installation." ;;
esac

case $change in
    new) ln -T -- "$stage/reconsole" "$exe" ;;
    upgrade)
        backup=$(mktemp -d "$bin/.reconsole-backup.XXXXXXXX")
        ln -- "$exe" "$backup/reconsole"
        printf 'Previous executable retained at %s/reconsole\n' "$backup"
        mv -Tf -- "$stage/reconsole" "$exe" ;;
esac
for index in "${!startup_files[@]}"; do
    mv -Tf -- "$profiles/$index" "${startup_files[$index]}"
done
printf 'Installed %s at %s\n' "$reported" "$exe"
printf 'Open a new shell or use the absolute path. Running managers and sessions were left alone.\n'
