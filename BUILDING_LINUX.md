# Building kaji on Linux

kaji is a terminal application; there is no desktop app to build. The Electron
desktop inherited from goose has been removed, and the planned Tauri v2 desktop on
ACP is not implemented yet (see [AGENTS.md](AGENTS.md)).

## Install from a checkout

The supported path is `./install.sh` at the repository root. The
[README](README.md#start) lists the Ubuntu/Debian packages it needs and what it
does. In short:

```bash
sudo apt-get update
sudo apt-get install -y build-essential pkg-config libssl-dev libdbus-1-dev libxcb1-dev curl ca-certificates
./install.sh
```

The binary is installed as `~/.local/bin/kaji` (override with `KAJI_INSTALL_DIR`).
Configuration lives under `~/.config/kaji`.

## Building by hand

```bash
source bin/activate-hermit
cargo build --release -p kaji-cli --bin kaji
```

The binary is `target/release/kaji`. The `Justfile` wraps the same build in
`just release-binary`, and `just release-lean` builds the lean variant. The
[README](README.md#build-variants) describes the build variants and which system
packages each one has been verified with. Embedded local inference
(`--features local-inference`) additionally needs `clang`.

## Android / Termux

Not verified. The `portable-default` feature set of `kaji-cli` leaves out
`system-keyring` (D-Bus Secret Service), which is not available on Android:

```bash
pkg install rust cmake protobuf clang build-essential
cargo build --release -p kaji-cli --bin kaji --no-default-features --features portable-default
```
