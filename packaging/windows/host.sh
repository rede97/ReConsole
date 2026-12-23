#!/usr/bin/env bash
# Standalone SDK host. Do not build or modify the upstream binary here.
set -euo pipefail
arch=${1:-}
case "$arch" in
    x64) digest=258e1df2ac793cbfec970a2bab4cabdcc13549ee9b4d60f34e549e6a73bfdce3 ;;
    arm64) digest=0f0e4a16ec3dc885ce70a79d789a1e4c7bc771b0b5e151b5b446ab3076547468 ;;
    *) echo 'Usage: bash packaging/windows/host.sh x64|arm64' >&2; exit 1 ;;
esac
mkdir -p target/dist
work=$(mktemp -d "target/host-$arch.XXXXXX")
trap 'rm -rf "$work"' EXIT
host=openconsole-rs-windows-$arch.zip
curl.exe --fail --silent --show-error --location --proto '=https' --proto-redir '=https' \
    "https://github.com/rede97/openconsole-rs/releases/download/v0.1.0/$host" -o "$work/$host"
echo "$digest  $work/$host" | sha256sum --check
bsdtar="${SYSTEMROOT:-$SystemRoot}/System32/tar.exe"
"$bsdtar" -xf "$work/$host" -C "$work" OpenConsole.exe LICENSE-Microsoft-Terminal
diff --strip-trailing-cr LICENSE-Microsoft-Terminal "$work/LICENSE-Microsoft-Terminal"
zip=reconsole-tty-windows-$arch.zip
"$bsdtar" -a -cf "$work/$zip" -C "$work" OpenConsole.exe LICENSE-Microsoft-Terminal
mv "$work/$zip" target/dist/
