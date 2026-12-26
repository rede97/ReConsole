#!/usr/bin/env bash
# Run from the repository root after building the selected GNU binaries.
set -euo pipefail

die() {
    echo "$*" >&2
    exit 1
}

[[ $# == 1 || ( $# == 2 && $2 == --single ) ]] || die "Usage: bash $0 x64|arm64 [--single]"
arch=$1
case $arch in
    x64)   triple=x86_64-unknown-linux-gnu; machine=3e00 ;;
    arm64) triple=aarch64-unknown-linux-gnu; machine=b700 ;;
    *) die "Unsupported architecture: $arch" ;;
esac
if [[ ${GITHUB_REF_TYPE:-} == tag ]]; then
    version=$(sed -n '/^\[workspace\.package\]/,/^\[/s/^version *= *"\([^"]*\)".*/\1/p' Cargo.toml)
    [[ -n $version && $GITHUB_REF_NAME == "v$version" ]] || die "Release tag $GITHUB_REF_NAME does not match v$version"
fi

check_elf() {
    # ELF64, little endian, e_machine at offset 18. No target execution required.
    local header
    header=$(od -An -tx1 -N20 "$1")
    header=${header//[[:space:]]/}
    [[ ${header:0:12} == 7f454c460201 && ${header:36} == "$machine" ]] || die "Expected a Linux $arch executable: $1"
}

mkdir -p target/dist
work=$(mktemp -d "target/package-linux-$arch.XXXXXXXX")
trap 'rm -rf -- "$work"' EXIT
if [[ ${2:-} == --single ]]; then
    single=$work/reconsole-linux-$arch-single
    install -m 0755 "target/single/$triple/release/reconsole" "$single"
    check_elf "$single"
    mv -f -- "$single" target/dist/
    exit 0
fi

cp "target/$triple/release/reconsole" "hosts/target/$triple/release/reconsole-pty" "$work/"
check_elf "$work/reconsole"
check_elf "$work/reconsole-pty"
for name in install.sh uninstall.sh install-common.sh reconsole@.service; do
    sed 's/\r$//' "packaging/linux/$name" > "$work/$name"
done

# Set archive modes explicitly, even on a checkout without Unix permission bits.
archive=$work/reconsole-linux-$arch.tar
options=(--owner=0 --group=0 --numeric-owner)
tar "${options[@]}" --mode=0755 -cf "$archive" -C "$work" reconsole reconsole-pty install.sh uninstall.sh
tar "${options[@]}" --mode=0644 -rf "$archive" README.md README.zh-CN.md assets/banner.png LICENSE-MIT LICENSE-APACHE \
    -C "$work" install-common.sh reconsole@.service
xz "$archive"
mv -f -- "$archive.xz" target/dist/
