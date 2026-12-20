# argus

Lightweight single-binary Linux system metrics collector, SQLite3 history
store, plain-text reporter, and terminal dashboard (TUI).

## Features

- Pure `/proc` sampling with zero external runtime dependencies or ports.
- Collects CPU% (with Steal%), Mem%, Swap%, Load1, active TCP connections,
  disk read/write I/O, and network RX/TX rates plus reboot-safe cumulative
  totals.
- Retains 365 days of 1-minute samples in SQLite3 (WAL mode).
- Interactive TUI with 1-second Live view (`L`), historical ranges
  (`1h / 24h / 7d / 30d / 1y`), P95/Mean toggle, and Braille charts.
- Plain-text `report` subcommand for quick SSH checks.

## Usage

```text
argus [tui] [--db PATH] [--range RANGE] [--iface IFACE] [--threshold 20] [--utc]
argus collect [--db PATH] [--interval 60] [--retention-days 365] [--iface IFACE]
argus report [--db PATH] [--range 7d] [--daily] [--utc]
```

Default TUI mode starts in 1-second Live view unless `--range` is provided.
Default database path is `/opt/argus/metrics.db` (overridable via `--db` or
`ARGUS_DB`).

### TUI Keybindings

- `0`: switch to 1-second Live mode (window scales with terminal width)
- `1`–`5`: switch history range (`1h`, `24h`, `7d`, `30d`, `1y`)
- `c` / `m` / `d` / `n` (or `Tab`): switch chart metric (`CPU` / `Mem` / `Disk` / `NIC`)
- `p`: toggle chart aggregation (`P95` / `Mean`, history view)
- `q` / `Esc`: quit

## Building Static Linux Binaries

```sh
make build-amd64   # target/x86_64-unknown-linux-musl/release/argus
make build-arm64   # target/aarch64-unknown-linux-musl/release/argus
make build-linux   # build both architectures
make check         # fmt, clippy, and unit tests
```

## systemd Deployment

Download the release tarball (`argus-linux-amd64.tar.gz` or
`argus-linux-arm64.tar.gz`), extract it, and run `install.sh`. This installs
the binary and SQLite database under `/opt/argus`, symlinks
`/usr/local/bin/argus`, configures `argus.service` with `adm` group access
(so members can run `argus` without `sudo`), and safely preserves existing
metrics data on upgrades:

```sh
tar -xzf argus-linux-amd64.tar.gz
cd argus-linux-amd64
sudo ./install.sh
```
