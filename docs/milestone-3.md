# Milestone 3: invoice, dashboard, cost of metering, soak

Single node: virtax 0.1.19 in WSL2 (kernel 6.18.71), Windows 11 laptop, 8 host CPUs.

## 1. Invoice: `tally invoice`

`tally` is a link to `tallyd`. `tally invoice [--from T] [--to T] [--machine ID|NAME] [--json]`.

Prices come from `/etc/tally/prices.toml` (`deploy/prices.toml`). They are **demo prices,
made up** and labelled as such on every invoice:

| item | price | quantity, as an exact integer |
|---|---|---|
| CPU used | 0.000050 per CPU-second | µs of the `virtax-cpu-N` threads (schedstat) |
| vCPUs while running | 0 (line off) | running µs × vCPUs |
| memory while running | 0.000004 per GiB-second | running µs × memory bytes |
| sent | 0.09 per GB (10^9 B) | bytes (TCX, = tap rx) |
| received | 0.01 per GB | bytes (TCX, = tap tx) |

Accounting rules:

- Prices are parsed exactly, as integers of 10^-12 of the currency.
- Every line is an exact fraction over one common denominator.
- The machine total and the grand total are summed exactly and rounded once, to 10^-6.
- The amounts shown on each line are rounded for display only.

Where the inputs come from:

- **Running time** comes from the ledger, clipped to the window. Each phase change's time
  is taken to the whole µs from its RFC 3339 text (the cluster gives ns, rounded half up).
- **Counters at "now"** are the daemon's live totals.
- **Counters at a time in the past** come from the last usage sample
  (`/var/lib/tally/usage.jsonl`, one every 10 s) at or before that time. The invoice
  prints when each reading was taken.

Nothing is estimated.

**Scripted test** (`tests/invoice-test`, log in `results/invoice-test-*.txt`).

Inputs:

- inv-a (1 vCPU, 256 MiB) sends 5 000 000 B to inv-b.
- It runs about 20 s and is then hibernated.
- It stays asleep for 45 s.

Results, ALL PASS:

- Billed running time is 19 278 200 µs. That equals the cluster's own `stopped->running`
  to `running->hibernated` interval to the µs. The ledger shows 46.9 s hibernated, which
  is not billed.
- Billed sent is 5 049 108 B and received is 23 678 B. Both equal the tap's sysfs
  counters, sampled every 0.1 s until the tap disappeared at hibernate. That is the
  milestone-1 prediction: Tally = sysfs, L2 frames without the FCS. 5 000 000 B of
  payload became 5 049 108 B on the wire.
- CPU used is 1.265651 s. An independent 10 Hz reading of the vCPU thread's schedstat
  gave 1.270945 s. Tally reads once a second, so the last fraction of a second before
  the threads exit is missed (5 ms here).

Two bugs this found, both fixed:

- **A 1 µs error.** Times went through an f64, which is about 0.24 µs coarse at today's
  epoch. They are now parsed from the text to integer µs.
- **CPU fell to 0 at hibernate.** The vCPU threads exit a moment before the VMM process,
  and a read in between saw none of them. A VMM's readings now never go down.

## 2. Dashboard

tallyd serves `dashboard/index.html` (built into the binary) on `127.0.0.1:7070`.
Windows reaches it at **http://localhost:7070/** through WSL's localhost forwarding
(checked with curl and Edge from Windows). Endpoints:

- `/api/live`: the last 150 per-second lines.
- `/api/events`: the last ledger lines.
- `/api/invoice`: the same `invoice::build` as the CLI.

Per machine, the page shows:

- name and id;
- a state badge with icon and label (running, asleep, waking, stopped, down);
- a sent/received rate sparkline for the last 2 minutes, with hover for the rates at
  any second;
- CPU % now (vCPU time over the last 3 s);
- totals.

Rows are sorted by name. Each machine's colour is the slot its id hashes to, or the
next free one if a machine already on screen has that slot. It is kept in the browser,
so a colour follows its machine and never its row.

There is also an events strip from the ledger, and an invoice panel.

The page uses plain JS and SVG with no build step, on a white background. It was
checked at 1920×1080 in headless Edge; see `results/dashboard.png`.

## 3. Cost of metering

`bench/cost-of-metering`, with `bench/rr.c`: a static tool copied into the guests with
`vx machine exec --input`.

The setup:

- Machines: cm-a → cm-b, and cm-a → web (nginx), each 1 vCPU / 256 MiB, all on tally-net.
- Attached and detached alternate, with the order swapped every round, for 7 rounds each.
- After each attach (`systemctl start tally`) or detach (`stop` + `tallyd detach`)
  there is a 10 s settle, and there is one warm-up run.
- The timed rounds run with BPF stats off. Then one extra attached run with
  `kernel.bpf_stats_enabled=1` gives the BPF cost, and the setting goes back to 0.

| | attached | detached | change |
|---|---|---|---|
| throughput, 1 GiB over one TCP connection, median | 3267.7 MB/s | 3335.3 MB/s | −2.0 % |
| throughput, worst of 7 | 2691.9 MB/s | 2653.9 MB/s | +1.4 % |
| HTTP round trip p50 (10 000 keep-alive GETs), median | 133.0 µs | 133.9 µs | −0.7 % |
| p50, p95 of runs | 157.0 µs | 155.7 µs | +0.8 % |
| HTTP round trip p99, median | 455.0 µs | 442.1 µs | +2.9 % |
| p99, p95 of runs | 509.5 µs | 526.6 µs | −3.3 % |

Every difference is inside the run-to-run spread, which is about ±15 % on throughput on
this laptop. Tally's cost is not measurable here.

BPF run time per packet (per skb; a GSO super-frame is one run):

- `tally_sent`: 121 ns.
- `tally_recv`: 59 ns.

Both were measured with bpf_stats, which adds its own cost per run. 1 GiB took about
60 000 runs per direction, so about 11 ms of CPU per GiB, or about 3 % of one core while
the transfer runs at 3.3 GB/s.

A first run without the settle is kept as `results/cost-of-metering-20261224-0649.txt`.
In it, tallyd's startup work landed inside each attached round, and attached looked up
to 35 % worse at p99. Measuring a meter has to keep the meter's own start-up out of
the window.

## 4. Soak

`tests/soak-setup` and `tests/soak-run`. The result file is
`results/soak-20261224-0803.txt`.

**Load.** 10 machines for 31 minutes (08:03:29 to 08:34:39 UTC, a 1870 s window):

- cm-a → cm-b: 10 MB every 5 s, 3.67 GB in all. cm-b also burns CPU 2 s in every 10.
- web and web2 (nginx), each with a waking host, get one request every 100 s from Windows.
- idle-1 to idle-6 (alpine, opted in to sleep) sit hibernated.

**How it was checked:**

- Every tap's own sysfs counters are read 20 times a second, per machine and ifindex, so
  taps that come and go are seen.
- The traffic generator is stopped at both ends of the window, so the readings at the
  start and end are taken with no traffic in flight.
- The WSL page cache is dropped every 2 minutes to keep Windows memory free.

| check | result |
|---|---|
| Tally total == sum of sysfs deltas, cm-a and cm-b | **PASS**, to the byte: 3 674 423 326 B and 1 049 174 B each way |
| idle-1 to idle-6 | PASS (0 = 0) |
| web, web2 | **FAIL**: Tally +7 770 B received that the tap's tx counter does not have (see below) |
| ledger duplicate positions | none |
| ledger chain gaps | none |
| running + hibernated + other == wall, every machine | equal to the ms (1870.004 s) |
| tallyd CPU, 10 machines, 31 min | 1.01 % of one core, RSS 6.6 MiB |

The tallyd CPU above is inflated by a bug found in this run (see below). The second run,
before that bug showed, measured 0.44 % of one core with the same 10 machines over 31 min.

### What the soak found

1. **virtax ran out of disk segments.**
   - Every hibernate adds a memory layer to the machine's disk. In the second run, web
     and web2 each hibernated and woke about 25 times.
   - The last cluster events for web and web2 are from about 07:51. After that the
     worker log shows segment requests refused: "the pool has 190 segments free and
     keeps 192".
   - web and web2 then hung with the phase still "running": requests gave 502, and
     hibernate was refused ("the machine cannot do this in the phase it is in").
   - This is virtax's own capacity rule, and it was left alone. Removing the soak's
     machines afterwards brought web back to a clean hibernate.
   - Billing follows the cluster's phase, so the hung time is billed as running. That is
     correct by the cluster's record, but worth knowing.

2. **Frames to a hung guest are counted but never delivered.**
   - The TCX egress hook counts a frame when it is handed to the tap.
   - The tap's `tx_bytes` counts it only when the VMM reads it off the queue.
   - A hung VMM reads nothing. The ingress proxy's connection attempts (7 770 B =
     105 SYN frames of 74 B) were counted by Tally but never reached the guest.
   - With a healthy guest the two are equal, as cm-a and cm-b show over 3.67 GB.
   - This is a real limitation of metering at the tap: Tally would bill a hung machine
     for traffic it never took. A fix would need the tap's queue drops, or the VMM's own
     counts. It is not done.

3. **Tally retried a refused hibernate every second.** That came to 2 135 retries per
   machine, 4 400 ledger lines and about twice the CPU. Fixed: after a refusal the next
   try waits 60 s, doubling to 15 minutes, and a phase change from the cluster resets it.

### Earlier runs, kept

- `soak-20261224-0700-stopped-at-24min.txt`: 12 machines. Claude Code's host stopped
  its watcher at minute 24 because Windows was low on memory (418 MB at one point). The
  samples were lost. N was cut to 10.
- `soak-20261224-0728-window-skew.txt`: 10 machines, 31 min. cm-a and cm-b were off by
  +50 MB, about one 10 MB transfer at each end. Tally's start and end readings and the
  sampler's first and last readings were taken at slightly different moments while
  traffic was flowing. The end readings were therefore moved inside a quiet gap.
  Ledger and phase checks: all equal.

## Fixed in this milestone: a re-attach counted a tap's history twice

The bug:

- When tallyd starts and finds a tap with no links (after `tallyd detach`, or a reboot
  of the links), it seeds the tap with what the tap carried before Tally attached:
  sysfs minus BPF.
- If Tally had already counted that tap before the links were lost, that history was
  added a second time.

How it was found: the cost-of-metering benchmark detached and re-attached about 22
times, and cm-a showed **127 GB sent** where about 30 GB had really been sent.

The fix:

- `meters.json` now keeps each live tap's name and the WSL instance start.
- On load, a meter whose links are gone but whose tap is still there (same name, same
  ifindex, same instance) gives what was already counted.
- That amount is taken off the new seed.

`tests/restart-test` covers it. It sends traffic, restarts tallyd with the links kept,
sends again, stops and detaches, sends while detached, starts, and sends again. Tally's
change must equal the tap's change:

- First attempt at the fix, which did not yet save the tap name
  (`restart-test-20261224-0725.txt`): FAIL, +32.5 GB.
- After (`restart-test-20261224-0802.txt`): **PASS**, 200 221 198 B = 200 221 198 B.

**The totals of cm-a, cm-b and web stay inflated.** The ledger and the meters keep what
was recorded, and no total was edited by hand. On the dashboard, cm-a shows 172 GB sent
and cm-b 172 GB received. Both include the benchmark's double counts from before the
fix. The invoice test, the restart test and the final soak measure deltas on fresh
machines or fresh windows, so they are unaffected.

## RAM

WSL has 4.9 GB. The guard acts below 450 MB free on
Windows.

- During the cost benchmark: 352 MB once. Dropping caches helped; no build was running.
- At 07:26 UTC, during setup and the restart test: 363 MB.
- At 08:40 UTC, during the final invoice test and a rebuild: 399 MB.
- During the final soak, lowest 550 MB.

Each time a build was stopped, or none was running. The 12-machine soak was given up for
10 machines for this reason.
