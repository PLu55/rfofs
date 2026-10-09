# RFofs

See **[MANUAL.md](MANUAL.md)** for the user manual: running the server,
output modes (including the AmbiX ambisonic format), and the client API.

## Installation

### Binary only (`rfofs`)

    cargo install --path . --bin rfofs

This workspace's `.cargo/config.toml` sets `[install] root = "/usr/local"`,
so this installs to `/usr/local/bin/rfofs` by default. Override the
destination with `--root <dir>`.

**Always pass `--bin rfofs` explicitly.** Without it, `cargo install --path
.` installs every binary target in this package, including the internal
`jack_probe` dev tool (`src/bin/jack_probe.rs`), which is not meant to be
installed system-wide.

### Binary + client library

    make build
    sudo make install

`make build` compiles `rfofs`, `rfofs-client` and `rfofs-offline` as your
normal user. `make install` then copies `rfofs` (to `$(PREFIX)/bin`), the
shared libraries `librfofs_client.so` and `librfofs_offline.so` (to
`$(PREFIX)/lib`), and their C headers, `rfofs_client.h` and
`rfofs_offline.h` (to `$(PREFIX)/include`) — it never invokes `cargo`, so it's
safe to run under `sudo` (running `cargo build` itself as root would leave
root-owned files under `./target/` and break later unprivileged builds).
`PREFIX` defaults to `/usr/local`, matching the `cargo install` default
above. Override it with `make install PREFIX=/opt/rfofs` (drop `sudo` if
`PREFIX` is user-writable).

See `rfofs-client/README.md` for the library's C API and how external
processes (e.g. Racket) load and use it.

Uninstall with:

    sudo make uninstall
    sudo make uninstall PREFIX=/opt/rfofs   # if installed to a custom prefix

### Optional features

`rfofs` has scheduling/performance statistics tracking off by default, so
the audio thread pays no counter-tracking cost. Enable it with the
`statistics` Cargo feature:

    cargo build --release --workspace --features statistics

(`make build` doesn't currently pass through feature flags, so build with
the `cargo` command above instead when you want stats, then `sudo make
install` as usual to install the resulting binary/library.)

With this feature, the running `rfofs` server keeps its scheduling stats
(rejected/admitted FOF counts, live queue size, a histogram of how many
slots ahead of the wheel's current slot each admitted FOF landed in, and
high-water marks of the busiest slot's occupancy and the ingress ring's
occupancy — see `QueueStats` in `src/queue.rs`) up to date in the shared
control block, readable live via `rfofs-client`'s `rfofs_get_stats`. A connected client can check
`rfofs_stats_enabled` to tell whether the server it's attached to was built
with this feature — without it, `rfofs_get_stats` still succeeds but every
field reads back as 0. See
[`rfofs-client/STATS.md`](rfofs-client/STATS.md) for what each field means.

### Portability note

`.cargo/config.toml` sets `rustflags = ["-C", "target-cpu=native"]`, so
release builds — including anything produced by the commands above — are
compiled for the exact CPU of the machine that built them. Don't copy these
binaries/libraries to a different machine; rebuild there instead.
