# argus

Lightweight single-binary Linux system metrics collector, SQLite3 history store,
plain-text reporter, and terminal dashboard (TUI).

![argus TUI](assets/screenshot.jpg)

## Features

- Pure `/proc` and `/sys` sampling with zero external runtime dependencies or
  ports.
- Collects CPU% (with Steal%), Mem%, Swap%, Load1, active TCP connections, disk
  read/write I/O, and network RX/TX rates plus reboot-safe cumulative totals.
- Retains 183 days (6 months) of 1-minute samples in SQLite3 (WAL mode),
  committed in 15-sample batches.
- Interactive TUI with 1-second Live view (`0`), historical ranges
  (`1h / 24h / 7d / 30d / 6m`), P95/Mean toggle, and Braille charts.
- Plain-text `report` subcommand for quick SSH checks.

## Usage

Expected usage is to deploy the collector via systemd service first, then
inspect metrics with `argus` (TUI) or `argus report`.

### Systemd Deployment

Download the latest release tarball (supports Linux `x86_64` and `aarch64`),
extract it, and run `install.sh`. This installs the binary and SQLite database
under `/opt/argus`, symlinks `/usr/local/bin/argus`, configures `argus.service`,
and preserves existing metrics data on upgrades:

```sh
url="https://github.com/ymattw/argus/releases/latest/download/argus-linux-$(uname -m).tar.gz"
curl -fsSL "$url" | tar -xzf -
cd argus-linux-$(uname -m) && sudo ./install.sh
```

The collector starts as `argus collect` via `argus.service` and uses fixed
values optimized for minimal CPU, memory, and disk writes: 60s sampling
interval, 15-sample batch commit, and 183-day (6-month) retention.

### TUI mode

```sh
argus [tui]
```

Starts in 1-second Live view; press `1`–`5` to switch to historical ranges.

Any non-root user can run `argus` in Live view. To view historical data or
`argus report` without `sudo`, add your user to group `adm` and re-login:

```sh
sudo usermod -aG adm "$USER"
```

Keybindings:

- `0`: switch to 1-second Live mode (window scales with terminal width)
- `1`–`5`: switch history range (`1h`, `24h`, `7d`, `30d`, `6m`)
- `c` / `m` / `d` / `n` (or `Tab`): switch chart metric (`CPU` / `Mem` / `Disk`
  / `NIC`)
- `p`: toggle chart aggregation (`P95` / `Mean`, history view)
- `←` / `→`: step backward / forward in time (Live retains up to 1h; history
  steps by selected range)
- `q` / `Esc`: quit

### Quick report

```sh
argus report [--range 7d] [--daily]
```

Prints a plain-text summary for quick SSH checks. `--range` accepts `1h`, `24h`,
`7d` (default), `30d`, or `6m`; pass `--daily` to include a per-day P95 and
total traffic breakdown.

## Build and deployment from source

```sh
make build-amd64   # target/x86_64-unknown-linux-musl/release/argus
make build-arm64   # target/aarch64-unknown-linux-musl/release/argus
make build-linux   # build both architectures
make dist-amd64    # dist/argus-linux-x86_64.tar.gz (+ .sha256)
make dist-arm64    # dist/argus-linux-aarch64.tar.gz (+ .sha256)
make dist          # package both release tarballs
make check         # fmt, clippy, and unit tests
```

To deploy or upgrade from a locally built tarball without publishing a release:

```sh
make dist-amd64   # or dist-arm64 for ARM64
scp dist/argus-linux-x86_64.tar.gz myserver:
ssh -t myserver 'tar -xzf argus-linux-$(uname -m).tar.gz && sudo argus-linux-$(uname -m)/install.sh'
```
