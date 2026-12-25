#!/usr/bin/env bash
# Compatibility fixture only. Never ship it as the current persistent host.
set -euo pipefail
arch=${1:-}
case "$arch" in
    x64) triple=x86_64-pc-windows-msvc ;;
    arm64) triple=aarch64-pc-windows-msvc ;;
    *) echo 'Usage: bash packaging/windows/legacy-host.sh x64|arm64' >&2; exit 2 ;;
esac
rustc -vV | tr -d '\r' | grep -Fx "host: $triple" >/dev/null || {
    echo "Use the native $triple compiler" >&2; exit 1;
}

# The v0.1.0 release assets are gone. Build the original persistent host,
# not today's headless-only OpenConsole, and verify both source pins.
mkdir -p target/legacy-host
src=$(mktemp -d target/v1.XXXXXX)
trap 'rm -rf "$src"' EXIT
git clone --quiet --depth 1 --single-branch --branch v0.1.0 \
    https://github.com/rede97/openconsole-rs.git "$src"
(
    cd "$src"
    test "$(git rev-parse HEAD)" = e8cfa2f4a32622d7d38238128cac684b63397b33
    tag=$(tr -d '\r\n' < terminal.version)
    git clone --quiet --depth 1 --single-branch --branch "$tag" \
        https://github.com/microsoft/terminal.git terminal
    test "$(git -C terminal rev-parse HEAD)" = "$(git rev-parse HEAD:terminal)"
    cargo build --release --locked --bin OpenConsole --target-dir target
)
cp "$src/target/release/OpenConsole.exe" "$src/LICENSE-Microsoft-Terminal" target/legacy-host/
