#!/usr/bin/env bash
# Run in Git Bash from the repository root after cargo build --release --locked.
# Set RELEASE_DIR for cross-built binaries and ISCC for a custom Inno Setup 6 path.
set -euo pipefail

die() {
    echo "$*" >&2
    exit 1
}

(( $# == 1 || $# == 2 )) || die "Usage: bash $0 x64|arm64 [version]"
arch=$1
case "$arch" in
    x64)
        machine=8664
        ;;
    arm64)
        machine=aa64
        ;;
    *) die "Unsupported architecture: $arch" ;;
esac

version=${2:-$(sed -n '/^\[workspace\.package\]/,/^\[/s/^version *= *"\([^"]*\)".*/\1/p' Cargo.toml)}
[[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+([-+][a-zA-Z0-9.+-]+)?$ ]] || die "Invalid version: $version"
if [[ ${GITHUB_REF_TYPE:-} == tag && $GITHUB_REF_NAME != "v$version" ]]; then
    die "Release tag $GITHUB_REF_NAME does not match v$version"
fi

if [[ -z ${ISCC:-} ]]; then
    for dir in 'C:/Program Files (x86)' "$LOCALAPPDATA/Programs"; do
        if [[ -f "$dir/Inno Setup 6/ISCC.exe" ]]; then
            ISCC="$dir/Inno Setup 6/ISCC.exe"
            break
        fi
    done
    ISCC=${ISCC:-$(command -v ISCC.exe)} || die 'Set ISCC to the path of Inno Setup 6.5+ ISCC.exe'
fi

# The DOS header points to the PE signature followed by the COFF machine word.
# Both Windows targets are little-endian, so od reads these fields directly.
check_pe() {
    local file=$1 expected=$2 mz offset header
    mz=$(od -An -tx2 -N2 "$file")
    [[ ${mz//[[:space:]]/} == 5a4d ]] || die "Not a Windows executable: $file"
    offset=$(od -An -tu4 -j60 -N4 "$file")
    header=$(od -An -tx2 -j "$offset" -N6 "$file")
    [[ ${header//[[:space:]]/} == 45500000"$expected" ]] || die "Expected PE machine 0x$expected: $file"
}

mkdir -p target/dist
work=$(mktemp -d "target/package-$arch.XXXXXX")
trap 'rm -rf "$work"' EXIT
src=$work/payload
mkdir -p "$src/assets"
cp assets/banner.png "$src/assets/"
release=${RELEASE_DIR:-target/release}
cp "$release/reconsole.exe" "$release/luncher.exe" README.md README.zh-CN.md "$src/"
check_pe "$src/reconsole.exe" "$machine"
check_pe "$src/luncher.exe" "$machine"

bash packaging/windows/host.sh "$arch"
bsdtar="${SYSTEMROOT:-$SystemRoot}/System32/tar.exe"
"$bsdtar" -xf "target/dist/reconsole-tty-windows-$arch.zip" -C "$src"
check_pe "$src/OpenConsole.exe" "$machine"

zip=reconsole-windows-$arch.zip
setup=reconsole-setup-$arch.exe
"$bsdtar" -a -cf "$work/$zip" -C "$src" \
    reconsole.exe luncher.exe OpenConsole.exe README.md README.zh-CN.md assets/banner.png LICENSE-Microsoft-Terminal
MSYS2_ARG_CONV_EXCL='*' "$ISCC" \
    "/DArch=$arch" "/DVersion=$version" "/DSourceDir=$(cygpath -aw "$src")" \
    "/O$(cygpath -aw "$work")" packaging/windows/setup.iss
# Inno Setup 6 uses an x86 bootstrapper on both targets.
check_pe "$work/$setup" 014c
mv "$work/$zip" "$work/$setup" target/dist/
