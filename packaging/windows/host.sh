#!/usr/bin/env bash
# Package the independent Rust host, never the upstream ConPTY executable.
set -euo pipefail
arch=${1:-}
case "$arch" in
    x64) triple=x86_64-pc-windows-msvc ;;
    arm64) triple=aarch64-pc-windows-msvc ;;
    *) echo 'Usage: bash packaging/windows/host.sh x64|arm64' >&2; exit 2 ;;
esac
config=${OPENCONSOLE_CORE_CONFIG:-target/core-sdk/core.toml}
[[ -f $config ]] || { echo 'Set OPENCONSOLE_CORE_CONFIG to the exported Core SDK core.toml' >&2; exit 1; }
rustc -vV | tr -d '\r' | grep -Fx "host: $triple" >/dev/null || {
    echo "Use the native $triple compiler and matching Core SDK" >&2; exit 1;
}
cargo --config "$config" build --release --locked --manifest-path hosts/Cargo.toml \
    -p reconsole-tty-windows --bin OpenConsole --target-dir hosts/target
mkdir -p target/dist
work=$(mktemp -d "target/host-$arch.XXXXXX")
trap 'rm -rf "$work"' EXIT
cp hosts/target/release/OpenConsole.exe LICENSE-Microsoft-Terminal "$work/"
zip=reconsole-tty-windows-$arch.zip
"${SYSTEMROOT:-$SystemRoot}/System32/tar.exe" -a -cf "$work/$zip" -C "$work" OpenConsole.exe LICENSE-Microsoft-Terminal
mv "$work/$zip" target/dist/
