# Tally

Tally meters virtax machines and puts them to sleep when they are idle.

- **Bytes** come from the kernel, counted on each machine's tap. They match the tap's
  own counters to the byte.
- **CPU** comes from the machine's VMM process and vCPU threads in /proc.
- **Billable time** comes from an append-only ledger of the cluster's own phase
  events.
- An **invoice** and a live **dashboard** are built from those three.
- Opted-in machines that go idle are hibernated. A request through a waking host
  brings them back in about 0.3 s.

Tally never changes virtax's own programs, maps, pins, services or settings.
`tallyd detach` removes every trace of it.

![The dashboard: seven machines, their traffic, state and running time, the invoice so far and the ledger's events](results/dashboard.png)

## How it fits together

```mermaid
flowchart LR
  subgraph node["virtax node (kernel 6.18)"]
    G["guest (VMM)"] -- "frames the guest writes" --> T(("tap<br/>virtax-x…"))
    T -- "frames for the guest" --> G
    T -. "TCX ingress: tally_sent" .-> MS[("TALLY_SENT<br/>per-CPU hash")]
    T -. "TCX egress: tally_recv (offered)" .-> MR[("TALLY_RECV<br/>per-CPU hash")]
    T -. "tx counters: received<br/>(bumped in tun_put_user)" .-> SY["sysfs + netlink<br/>DELLINK stats"]
    P["/proc: VMM and<br/>virtax-cpu-N threads"]
    VX["virtax cluster<br/>vx cluster events"]
  end
  MS --> D["tallyd"]
  MR --> D
  SY --> D
  P --> D
  VX -- "phase events" --> D
  D --> L[("ledger.jsonl<br/>append-only")]
  L --> I["tally invoice"]
  D --> DB["dashboard :7070"]
  D -- "idle 60 s and opted in:<br/>vx machine hibernate" --> VX
  U["visitor"] -- "https request" --> H["waking host"] -- "wakes the machine" --> VX
```

1. **On the tap.** Two small TCX programs (`bpf/tally.bpf.c`) sit on every
   `virtax-x*` tap. `tally_sent` on ingress counts what the guest sends. `tally_recv`
   on egress counts what is offered to the guest. Each adds `skb->len` and one packet
   to a per-CPU hash keyed by ifindex, never touches the packet, and returns
   `TCX_NEXT`, so virtax's own programs run as before.
2. **Received.** What the guest actually takes off the tap is read from the tap's tx
   counters, which the kernel bumps in `tun_put_user`. The last reading of a tap that
   goes away comes from the netlink `RTM_DELLINK` message (`IFLA_STATS64`).
   Offered minus received is shown as *not delivered*.
3. **tallyd** (Rust, aya):
   - attaches the moment netlink reports a new tap, and pins the links under
     `/sys/fs/bpf/tally`;
   - adds up each machine's totals across all the taps it has had (a tap gets a new
     ifindex on every wake);
   - reads CPU once a second;
   - follows `vx cluster events` into `/var/lib/tally/ledger.jsonl`;
   - hibernates opted-in idle machines;
   - serves the dashboard.
4. **Invoice and dashboard** read the ledger and the saved samples. Every amount is an
   exact fraction, and only the total is rounded.

## Install (single node)

You need a single-node virtax install (0.1.19 here) on Linux 6.6 or later, for TCX. You
also need clang and Rust. As root:

    cargo build --release
    install target/release/tallyd /usr/local/bin/; ln -sf tallyd /usr/local/bin/tally
    install -d /etc/tally; cp deploy/tally.toml deploy/prices.toml /etc/tally/
    cp deploy/tally.service /etc/systemd/system/; systemctl enable --now tally

Then open `http://127.0.0.1:7070/`. Windows reaches it at `http://localhost:7070/`
when virtax runs in WSL.

To let a machine sleep, label it: `vx machine update <machine> --label tally.sleep=yes`.

    tally invoice [--from T] [--to T] [--machine ID|NAME] [--json]
    tally status                       # the latest per-machine line
    tally reset --all --reason TEXT    # every meter to zero, with a ledger entry
    tallyd once                        # raw per-tap counters from the pinned maps
    tallyd detach                      # stop tallyd, remove every Tally link and pin

T is RFC 3339 (`2026-12-24T06:00:00Z`), unix seconds, or relative (`-10m`).

### Settings (`/etc/tally/tally.toml`)

- `idle_after_secs` (default 60) and `idle_threshold_bytes` (512): a machine is idle
  when it moves at most that many bytes in that many seconds.
- `sleep_label` (`tally.sleep=yes`): only machines with this label are ever hibernated.
- `dashboard` (`127.0.0.1:7070`) and `prices_file` (`/etc/tally/prices.toml`; the
  demo prices are made up).
- `vx`, `api`, `api_key_file` and `state_dir`.

## The demo

`demo/setup.sh` runs once, off camera. It makes five machines and puts them to sleep.
`demo/run.sh` then runs the following steps in about 80 s:

1. It wakes the five machines.
2. It sends 300 requests through the waking host. The machine's bar moves on the
   dashboard.
3. It waits until Tally hibernates the idle machine.
4. It sends one request, which wakes the machine, and prints the time.
5. It prints the invoice.
6. It sends 10 MB between two machines and compares Tally's numbers with the kernel's.

A recorded run is in `results/demo-run-*.txt`.

## Measured

Every number below comes from a test in `tests/` or `bench/`, and its full log is in
`results/`. The node is a laptop: WSL2, 4.9 GB of memory, kernel 6.18.71, virtax 0.1.19.

| what | result | test, log |
|---|---|---|
| exact bytes, 1 KB, 1 MB and 100 MB each way between two machines | Tally == tap sysfs counters, bytes and packets, every run | `tests/tally-test`, `tally-test-20261224-0551.txt` |
| received is what the guest takes, healthy guest, 20 MB | received == tap tx == offered: 20 024 190 B | `tests/delivery-test`, `delivery-test-20261224-0900.txt` |
| received, guest whose VMM is stopped, 40 pings | offered +3 920 B, received +0 (== tap tx), 3 920 B shown as not delivered; equal again after SIGCONT | same |
| totals through a tallyd restart and two detach/attach cycles | sent 300 351 430 B == sysfs rx; received 55 950 B == sysfs tx | `tests/restart-test`, `restart-test-20261224-0905-after-fix.txt` |
| invoice, scripted run with 45 s asleep | billed µs == cluster running interval (18 347 282 µs); bytes == sysfs | `tests/invoice-test`, `invoice-test-20261224-0840.txt` |
| soak, 10 machines, 10 min, web waking every 100 s | every machine Tally == sysfs (cm-a 1 191 545 176 B); running + hibernated == wall time; no duplicate ledger positions | `tests/soak-run`, `soak-20261224-0907.txt` |
| soak, 10 machines, 31 min | bytes exact on the busy pair; found the offered/received gap that led to item 2 above | `soak-20261224-0803.txt` |
| cost of metering, 1 GiB TCP, median of 7 | 3 267.7 MB/s attached vs 3 335.3 detached (−2.0 %; worst of 7: +1.4 %) | `bench/cost-of-metering`, `cost-of-metering-20261224-0651.txt` |
| cost of metering, HTTP round trip p50 / p99 | 133.0 / 455.0 µs attached vs 133.9 / 442.1 µs detached | same |
| tallyd itself, 10 machines | 0.33 % of one core, 6.6 MiB RSS (10 min); 1.01 %, 6.6 MiB (31 min) | the soaks |
| hibernate (`vx machine hibernate --wait`) | 0.61 to 1.11 s | `docs/milestone-2.md` |
| request to a hibernated machine through a waking host | first byte 0.22 to 0.35 s, HTTP 200 (awake: 0.017 to 0.04 s) | `docs/milestone-2.md`, `soak-requests` log |

The cost-of-metering differences go both ways and are inside the run-to-run spread. On
this laptop the meter's cost is too small to measure.

## How the numbers are kept

- **Bytes are L2 frames**, `skb->len`, without the FCS. These are the same numbers as
  the tap's own sysfs counters.
  - The guest uses vnet_hdr with TSO/GSO, so one skb can carry many TCP segments and
    count as one packet. In the 100 MB runs the average frame was about 4.9 KB.
  - So 10 000 000 B of payload shows as about 10 013 000 B: the TCP, IP and Ethernet
    headers, once per skb.
- **Sent** = TCX ingress = tap rx.
- **Offered** = TCX egress: every frame the kernel queued for the guest.
- **Received** = tap tx: what the guest's VMM read off the tap. This is what is
  billed.
  - A frame offered to a guest that never reads it is not billed. It shows as *not
    delivered*: it was dropped, or it is still in the queue.
  - The peer asked for received to come from an fexit program on `tun_put_user`. On
    this kernel `tun_put_user` is inlined into `tun_do_read` and is not in kallsyms,
    so no fexit can attach. The tap's tx counters are bumped in that same function,
    so they are the same number. Tally reads them from sysfs while the tap lives, and
    from the `RTM_DELLINK` stats when it goes.
- **Phases.**
  - Phase changes are cluster events, written once each and keyed by their stream
    position.
  - If the whole node was down while the ledger said `running` (a WSL restart), that
    time is recorded as `down`.
  - Billable time is time in `running` only, in whole µs.
- **Reset.** `tally reset --all --reason TEXT` sets a zero point on every meter. It
  writes a `reset` line to the ledger and keeps the old usage file. The invoice never
  reaches back past it. The one reset so far is at 2026-12-24T09:05:14Z: it removed
  the totals inflated by the re-attach bug described in `docs/milestone-3.md`.
- **Hibernate refused.** When virtax refuses a hibernate, Tally writes a
  `hibernate_refused` ledger line and shows the machine as *stuck* on the dashboard.
  It retries after 60 s, doubling up to 15 min. Billing still follows the cluster's
  phase.

## Limitations

- **Single node, in WSL.** Tally is built and tested on one virtax node inside WSL2.
  On several nodes it would run once per worker. The invoice would then need to merge
  the ledgers, which is not built.
- **virtax's disk segment pool.** After about 25 hibernate/wake cycles per machine,
  the worker refused disk segments and two machines hung (`docs/virtax-notes.md`).
  Tally shows them as stuck but cannot fix it. Not reported upstream yet.
- **Operator key.** Tally uses the install's operator API key, because `vx key create`
  refuses an API key ("only a person who is signed in can do this"). It passes the key
  only in the environment of the `vx` child processes, and never prints or logs it. To
  give Tally a key of its own: run `vx login`, then `vx key create --name tally`, and
  point `api_key_file` at the new key.
- **Ingress from the node itself.** virtax's ingress refuses connections from the node
  to its own address, so the demo sends its requests with Windows' curl.
- **Prices** are made up, for the demo.
- **CPU is sampled once a second.** A machine that lives less than a second can be
  billed slightly less CPU than it used (3.7 ms in `invoice-test`).

## What was built during the hackathon

All of Tally was written during the buildathon, on 2026-12-24:

- the BPF program;
- the daemon: attach and pin, totals across taps, CPU meter, ledger, idle hibernate,
  reset, the delivered counters;
- the invoice and the dashboard;
- every test and benchmark in `tests/` and `bench/`, and the demo.

What already existed:

- virtax itself, which Tally uses but does not change;
- the WSL kernel 6.18.71, built from the virtax WSL instructions.

The notes for each milestone are in `docs/`.

## Layout

- `bpf/`: the TCX programs (C, built by clang from `tallyd/build.rs`). bpf-linker
  needs a full LLVM build, which this low-memory machine can't do.
- `tallyd/`: the daemon and the `tally` command.
- `dashboard/index.html`: the live page, built into tallyd. It is plain JS and SVG, with
  no build step.
- `deploy/`: the systemd unit, settings and demo prices.
- `tests/`, `bench/`, `demo/`, `docs/`, `results/`.

## Licence

- Tally's own code (`tallyd/`, `dashboard/`, the scripts) is under MIT or Apache-2.0,
  at your choice (`LICENSE-MIT`, `LICENSE-APACHE`).
- The BPF program in `bpf/` is under GPL-2.0, as programs that use the kernel's GPL
  helpers must be.
- virtax is not part of this repository, and its licences cover virtax only.
