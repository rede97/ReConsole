#!/usr/bin/env bash
# Compatibility fixture only. Never ship it as the current persistent host.
set -euo pipefail
arch=${1:-}
case "$arch" in
    x64) digest=258e1df2ac793cbfec970a2bab4cabdcc13549ee9b4d60f34e549e6a73bfdce3 ;;
    arm64) digest=0f0e4a16ec3dc885ce70a79d789a1e4c7bc771b0b5e151b5b446ab3076547468 ;;
    *) echo 'Usage: bash packaging/windows/legacy-host.sh x64|arm64' >&2; exit 2 ;;
esac
mkdir -p target/legacy-host
host=openconsole-rs-windows-$arch.zip
curl.exe --fail --silent --show-error --location --proto '=https' --proto-redir '=https' \
    "https://github.com/rede97/openconsole-rs/releases/download/v0.1.0/$host" -o "target/legacy-host/$host"
echo "$digest  target/legacy-host/$host" | sha256sum --check
"${SYSTEMROOT:-$SystemRoot}/System32/tar.exe" -xf "target/legacy-host/$host" -C target/legacy-host OpenConsole.exe LICENSE-Microsoft-Terminal
