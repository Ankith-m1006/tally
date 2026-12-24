# Tally

Metering and scale-to-zero for virtax machines.

- **Bytes** come from the kernel.
- **CPU** comes from /proc.
- **Billable time** comes from an append-only ledger of the cluster's own phase events.
- Opted-in machines that go idle are put to sleep. A request through a waking host
  brings them back.

## Parts

- `bpf/tally.bpf.c`: two TCX programs.
  - `tally_sent` sits on a machine tap's ingress, which carries the frames the guest sent.
  - `tally_recv` sits on its egress, which carries the frames the guest received.
  - Each adds `skb->len` and one packet to a per-CPU hash keyed by ifindex. It never
    touches the packet and returns `TCX_NEXT`.
  - The programs are written in C and built with clang (`-target bpf`), and aya loads
    the object. bpf-linker needs a full LLVM build, which this low-RAM machine can't do.
- `tallyd/`: the daemon (Rust, aya). It does the following:
  - **Taps.** It attaches to every `virtax-x*` tap the moment netlink reports it, pins
    the links under `/sys/fs/bpf/tally`, and adds up each machine's totals across all
    the taps it has had (a tap gets a new ifindex on every wake).
  - **CPU.** It reads each machine's VMM CPU: utime+stime, plus the `virtax-cpu-N`
    threads from stat and schedstat.
  - **Ledger.** It follows `vx cluster events` into `/var/lib/tally/ledger.jsonl`.
  - **Sleep.** It hibernates opted-in idle machines.
  - **Dashboard.** It serves the dashboard.
- `dashboard/index.html`: the live page, built into tallyd. It uses plain JS and SVG,
  with no build step.
- `deploy/`: `tally.service` (systemd), `tally.toml` (settings) and `prices.toml`
  (demo prices).
- `tests/`:
  - `tally-test`: exact bytes vs the kernel's tap counters.
  - `invoice-test`: a scripted invoice scenario.
  - `soak-setup` and `soak-run`: the soak.
- `bench/`: `rr.c`, a static guest benchmark tool, and `cost-of-metering`
  (Tally attached vs detached).
- `docs/`: notes and results for each milestone. `results/` holds the logs.

## Use (as root)

    cargo build --release
    install target/release/tallyd /usr/local/bin/; ln -sf tallyd /usr/local/bin/tally
    systemctl enable --now tally   # deploy/tally.service runs `tallyd run`

    tally invoice [--from T] [--to T] [--machine ID|NAME] [--json]
    tally status      # the latest per-machine line (/run/tally/stats.json)
    tallyd once       # raw per-tap counters from the pinned maps
    tallyd detach     # stop tallyd and remove every Tally link and pin

T is RFC 3339 (`2026-12-24T06:00:00Z`), unix seconds, or relative (`-10m`).

The dashboard is at `http://127.0.0.1:7070/` inside WSL. Windows reaches it at
`http://localhost:7070/` through WSL's localhost forwarding.

## Settings (`/etc/tally/tally.toml`)

- `idle_after_secs` (default 60) and `idle_threshold_bytes` (512): a machine is idle
  when it moves at most that many bytes in that many seconds.
- `sleep_label` (`tally.sleep=yes`): only machines with this label are ever hibernated.
- `dashboard` (`127.0.0.1:7070`) and `prices_file` (`/etc/tally/prices.toml`).
- `vx`, `api`, `api_key_file`, `state_dir`.

## The API key

Tally runs `vx` and needs an API key. It reads the virtax install's own operator key
file (`api_key_file`; here `~/virtax/.virtax-state/api-key`, readable by root only) and
passes the key only in the environment of the `vx` child processes. It never prints or
logs the key.

A key of its own would be better, but `vx key create` refuses an API key ("only a
person who is signed in can do this"). To give Tally its own key:

1. Sign in with `vx login`.
2. Run `vx key create --name tally`.
3. Point `api_key_file` at the new key.

## How the numbers are kept

- **Bytes.** Tally counts L2 frames without the FCS, per skb, so a GSO super-frame
  counts once. These are the same numbers as the tap's own sysfs counters.
- **Phases.**
  - Phase changes are cluster events, written once each and keyed by their stream
    position.
  - If the whole node was down while the ledger said `running` (a WSL restart), that
    time is recorded as `down`.
  - Billable time is time in `running` only, in whole µs.
- **Invoice.** Every amount is an exact fraction, and only the total is rounded.

Removing Tally (`tallyd detach`) leaves virtax exactly as it was. Tally never changes
virtax's programs, maps, pins or services.
