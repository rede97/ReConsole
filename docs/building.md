# Building ReConsole

[Home](../README.md) · [Source map](../crates/README.md) · [Deployment guide (中文)](guide.zh-CN.md)

Use Rust 1.89 or newer (edition 2024). Run the commands from the repository root. The main workspace builds the SDK and applications. The separate `hosts/` workspace builds the platform hosts. SDK users do not need a running manager, but do need a matching host beside the application.

## Linux

Building the service requires a C compiler for the bundled Zstd library. No separate Zstd installation is needed at runtime.

For a single executable, build the service with its optional PTY host. A separate target directory keeps it independent of the two-file build.

```sh
cargo build --release --locked -p reconsole-service --bin reconsole \
  --features single-binary --target-dir target/single
target/single/release/reconsole --help
```

For the default service and standalone host:

```sh
cargo build --release --locked -p reconsole-service
cargo build --release --locked --manifest-path hosts/Cargo.toml -p reconsole-tty-unix
cp hosts/target/release/reconsole-pty target/release/
```

The single executable needs `/proc` and `/dev/pts` but does not require a separate `reconsole-pty`. The default deployment and embedded applications use the standalone host. Both service builds speak the same protocol. Use different `--service` names to run them at the same time.

### Linux release packages

Native builds inherit the build machine's libc requirements. To match the glibc 2.17 release baseline, use Zig 0.15.2 and cargo-zigbuild 0.25.1 for **both** workspaces. The example uses x64; for ARM64 change `x86_64` to `aarch64` and `x64` to `arm64`.

```bash
args=(--release --locked --target x86_64-unknown-linux-gnu.2.17)
cargo zigbuild "${args[@]}" -p reconsole-service
cargo zigbuild "${args[@]}" --manifest-path hosts/Cargo.toml -p reconsole-tty-unix
cargo zigbuild "${args[@]}" -p reconsole-service --bin reconsole --features single-binary --target-dir target/single
bash packaging/linux/package.sh x64
bash packaging/linux/package.sh x64 --single
```

The outputs are `target/dist/reconsole-linux-x64.tar.xz` and `target/dist/reconsole-linux-x64-single`. The [Unix workflow](../.github/workflows/unix.yml) checks both executables, verifies the required glibc versions and reconnects to the original shell after a manager restart. See the [Unix host guide](../hosts/reconsole-tty-unix/README.md) for integration tests.

## Windows

Use stable Rust with the native MSVC target and matching Visual Studio C++ tools. Build the manager, CLI and login launcher:

```cmd
cargo build --release --locked -p reconsole-service -p reconsole-launcher
```

Copy the persistent `OpenConsole.exe` from the matching release to `target\release\`. Do not replace Windows system files. For a source build, export the Core SDK with `bash tools/export-core.sh` in an adjacent [openconsole-rs](https://github.com/rede97/openconsole-rs) checkout. Use the same Rust compiler, target and MSVC toolset for both projects. Back in ReConsole, run in Git Bash:

```bash
export OPENCONSOLE_CORE_CONFIG="$(cygpath -am ../openconsole-rs/target/core-sdk/core.toml)"
bash packaging/windows/host.sh x64
cp hosts/target/release/OpenConsole.exe target/release/
bash packaging/windows/package.sh x64
```

Packaging needs Inno Setup 6.5+ and `tar.exe`. Set `ISCC` or `RELEASE_DIR` to override discovery. For native Windows ARM64 use `arm64`. The installer and portable ZIP are written to `target/dist/`. The host-only ZIP is an intermediate artifact. See the [Windows host guide](../hosts/reconsole-tty-windows/README.md).

## macOS

The experimental macOS target provides the SDK and standalone host only. Use the native Apple toolchain:

```sh
cargo build --release --locked -p reconsole
cargo build --release --locked --manifest-path hosts/Cargo.toml -p reconsole-tty-unix
```

Place `hosts/target/release/reconsole-pty` beside the executable that embeds the SDK.

## Tests and publishing

```sh
cargo fmt --all --check
cargo fmt --manifest-path hosts/Cargo.toml --all --check
cargo test --release --locked -p reconsole -p reconsole-tty -p reconsole-protocol
```

On Linux and Windows also test `-p reconsole-service`; on Windows include `-p reconsole-launcher`. For a real session test set `RECONSOLE_TEST_HOST` to the absolute path of the matching standalone host, then run `cargo test --release --locked -p reconsole --test smoke -- --ignored --nocapture`.

The [release workflow](../.github/workflows/windows.yml) uses `OPENCONSOLE_CORE_SDK_RUN` to select the trusted Windows Core SDK. Re-export after a compiler change or artifact expiry. A matching `vX.Y.Z` tag builds the platform packages and publishes them together with `SHA256SUMS` after all checks pass.

The four Rust libraries use a separate [Trusted Publishing workflow](../.github/workflows/crates.yml). With Cargo 1.90+ run `bash packaging/crates.sh` for a dry run, or `bash packaging/crates.sh dry-run --allow-dirty` for a development checkout. Publish from a verified release tag after environment approval. Service binaries, launchers and hosts are not distributed through crates.io.
