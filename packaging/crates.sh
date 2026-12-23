#!/usr/bin/env bash
# Use stable Cargo's workspace publisher to resolve unpublished siblings in
# the same batch, then upload dependencies before their consumers.
set -euo pipefail

deps=(reconsole-tty reconsole-protocol reconsole-platform-windows reconsole-tty-windows reconsole-tty-unix)
crates=("${deps[@]}" reconsole)
args=(--registry crates-io --locked)
case "$*" in
    ''|dry-run) args+=(--dry-run) ;;
    'dry-run --allow-dirty') args+=(--dry-run --allow-dirty) ;;
    publish-deps|publish-sdk|publish)
        # crates.io allows a burst of five new names. First releases are
        # deliberately two separate operations; subsequent versions fit one batch.
        case "$1" in
            publish-deps) crates=("${deps[@]}") ;;
            publish-sdk) crates=(reconsole) ;;
        esac
        version=$(sed -n '/^\[workspace\.package\]/,/^\[/s/^version *= *"\([^"]*\)".*/\1/p' Cargo.toml)
        [[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || { echo 'Expected a stable workspace version' >&2; exit 1; }
        [[ $(git tag --points-at HEAD --list "v$version") == "v$version" ]] || { echo "Check out tag v$version before publishing" >&2; exit 1; }
        if [[ -n ${GITHUB_ACTIONS:-} && ${GITHUB_REF:-} != "refs/tags/v$version" ]]; then
            echo "Select tag v$version for the release workflow" >&2
            exit 1
        fi
        ;;
    *) echo 'Usage: bash packaging/crates.sh [dry-run [--allow-dirty] | publish-deps | publish-sdk | publish]' >&2; exit 2 ;;
esac
for crate in "${crates[@]}"; do
    args+=(-p "$crate")
done
cargo publish "${args[@]}"
