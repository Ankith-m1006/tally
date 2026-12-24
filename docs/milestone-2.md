# Milestone 2: keep-alive, CPU, ledger, scale to zero

Single node: virtax 0.1.19 in WSL2 (kernel 6.18.71), Windows 11 laptop.

## Step 0: keep WSL alive

- `[general] instanceIdleTimeout=-1` in `C:\Users\ankit\.wslconfig` works (WSL 2.6.2).
  Without it the Ubuntu instance stopped about 15 s after the last `wsl` command. That
  took down every virtax service, cleared /tmp, dropped all bpffs pins and gave taps new
  ifindexes.
- `deploy/tally.service` (After/Wants virtax-worker.service, Restart=always) runs `tallyd run`.
- Check: after `wsl --shutdown` and a plain start, virtax brought the machine back and tallyd
  reattached to its new tap, with no manual step. Totals carried on from `meters.json`.

## Step 1: hibernate and wake (nginx machine `web`)

| | time |
|---|---|
| `vx machine hibernate --wait` | 0.61 s first, then 0.89 to 1.11 s |
| `vx machine wake --wait` | 0.26 to 0.35 s |
| request through a `--wakes` host, machine hibernated | first byte 0.22 to 0.35 s (HTTP 200) |
| same request, machine awake | first byte 0.017 to 0.04 s |

- A public port (`vx port allocate`) does **not** wake a hibernated machine: 20 s timeout.
- A host made with `--wakes` does. On this node the host has to be a name that resolves
  to the ingress (`web.172-22-61-39.sslip.io`). The test calls it with
  `curl --resolve ...:443:172.22.61.39` from Windows. Port 80 of a host answers 308 to HTTPS.
- A hibernated machine has no tap. On wake the tap keeps its name but gets a new ifindex
  every time. tallyd sees the netlink event and attaches straight away.

## Step 2: CPU meter

Per machine: the VMM pid comes from the tap's fdinfo (`iff:`). `/proc/<pid>/stat`
utime+stime gives "VMM total", and the `virtax-cpu-N` threads give "vCPU only". Both are
reported in ticks converted with `sysconf(_SC_CLK_TCK)`, and the vCPU figure also from
schedstat (ns).

Proof: `timeout 10 sh -c 'while :; do :; done'` in a 1-vCPU guest:

| | measured | error vs 10 s |
|---|---|---|
| vCPU only (stat ticks) | 10.090 s | +0.090 s (+0.90 %) |
| vCPU only (schedstat) | 10.098 s | +0.098 s |
| VMM total | 10.110 s | |
| wall time of the exec call | 10.237 s | |

The error is the shell's own start and exit plus the exec agent, all on the same vCPU.
Idle nginx guest: 150 ms VMM total and 140 ms vCPU per minute (0.25 % of one core).

## Step 3: lifecycle ledger

`/var/lib/tally/ledger.jsonl` is append-only, one JSON object per line:

- `source: cluster`: a `machine-phase` event from `vx cluster events --json`, with its
  stream position `at`. After a restart tallyd resumes with `--after <last at>`, and
  positions it has already written are skipped.
- `source: observed`: the machine list shows a phase the ledger lacks (a machine new to
  the ledger, or a mismatch seen on two lists 10 s apart).
- `source: node`: the whole WSL instance was down while the ledger said running. A
  `running -> down -> running` pair covers that time: from tallyd's last save to its
  start in the new instance.
- `source: tally`: tallyd's own actions (hibernate, hibernate-failed).

Billable time is the time in `running` only, and it is computed from the ledger alone,
so a restart cannot double it. Checked twice:

- A tallyd restart left the events at 6, with no duplicate positions, and running_secs went on from 257.8 s.
- A WSL restart with the machine running: 80 s of wall clock, 38.5 s marked down, 41.5 s
  billed, which is the exact change in running_secs.

Event stream: tallyd follows `vx cluster events` (the same Events stream the SDK's
`watch()` reads) rather than linking the Rust SDK. The SDK pulls in tonic, prost and four
generated crates, which this 5 GB WSL could not build next to virtax. Swapping it in later
is a change to `vx.rs` only.

## Step 4: idle detector and scale to zero

`/etc/tally/tally.toml` (see `deploy/tally.toml`):

- `idle_after_secs = 60`.
- `idle_threshold_bytes = 512`.
- `sleep_label = "tally.sleep=yes"`.

A machine is idle when all of these hold:

- It has the label.
- It is `running`.
- It has been up on its current tap for at least `idle_after_secs`.
- Sent + received bytes in the last `idle_after_secs` are at most the threshold.

Threshold, measured: the idle nginx guest sent one 70-byte frame in 120 s, and ARP frames
are 42 bytes. 512 bytes allows several of those per window, while one HTTPS request and
reply is well over that. A machine without the label is never hibernated (checked: with
`tally.sleep=no` it stayed running).

Run: label set, three requests (first byte 0.58 s, 0.023 s, 0.024 s), then no traffic.

1. tallyd hibernated it about 61 s later (ledger: `action hibernate`, then the cluster's
   `running -> hibernated`).
2. A request through the waking host: HTTP 200, first byte 0.351 s.
3. The next requests: first byte 0.019 s and 0.017 s.

Network totals per machine carry across taps, so they survive hibernate, wake and restarts:

- When a tap goes away, its final counts are read and added to the machine's total
  before its map entry is removed.
- Traffic from before tallyd attached is taken from the tap's own counters; it is 0 B
  since the netlink attach.
- Checked after a wake: on the live tap, Tally sent 5888 B = sysfs rx 5888 B and Tally
  recv 2640 B = sysfs tx 2640 B.
- The M1 exact-byte test passes with the service running: 1 KB and 1 MB, both directions.

## Notes

- The API key: `vx key create` answers "only a person who is signed in can do this, not
  an API key", so tallyd reads the install's operator key file (root-only, never printed).
  A dedicated key needs `vx login` by a person.
