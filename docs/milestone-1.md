# Milestone 1: the network meter

Built and tested on 24 Dec 2026 inside WSL2 (Ubuntu, kernel 6.18.71-virtax-wsl2),
single-node virtax 0.1.19, Rust 1.100.1, aya 0.13.1, clang 21.1.8.

## Stack

- BPF in C, built with `clang -O2 -g -target bpf` from `tallyd/build.rs`, loaded by
  aya. This is the plan's fallback. bpf-linker was not tried: it needs a full LLVM
  build, and the laptop had 0.4 to 0.9 GB of Windows RAM free during the work.
- Loader `tallyd` in Rust with aya. Release build: 28 s cold, 2 jobs.

## How it attaches

- Both programs are TCX links: `tally_sent` on each tap's ingress, `tally_recv` on its egress.
- `tally_sent` uses `LinkOrder::first()`, so it runs before virtax's `at_the_machine`.
  `bpftool net` lists it first on every tap.
- Links and maps are pinned under `/sys/fs/bpf/tally` and nowhere else.
- Maps are pinned by name, so the counts survive a `tallyd` restart.
- When a tap is attached, its counters are reset to zero. A reused ifindex never
  inherits old counts.
- `tallyd` watches `RTMGRP_LINK` netlink events. A new tap is attached within a second.
  A removed tap's pins and map entries are dropped.

## Tap to machine

- Source: `/var/lib/virtax/worker/held.json`. This is the worker's own record of
  each machine's regions, taps and volumes, for example
  `"mch_…": {"taps": ["virtax-xba01046"], …}`.
- Cross-check: the `iff:` line in `/proc/<vmm pid>/fdinfo` gives `vmm_pid`.
  It agreed with `held.json` for every machine tested.
- Machine IDs agree with `vx machine list`.
- The VMM's command line and log do not name the machine, so they cannot be used for this.

## What is counted

- One count per skb, at the tap: `skb->len` is the whole L2 frame (Ethernet header
  included, no FCS).
- These are the same skbs and lengths the tun driver counts in
  `/sys/class/net/<tap>/statistics`: `rx` = sent by the guest, `tx` = received by the guest.
- The guest uses vnet_hdr with TSO/GSO on, so one skb can carry many TCP segments.
  In the 100 MB runs the average frame was about 4.9 KB, above the 1450 MTU.
- So Tally counts bytes as they cross the tap, one header set per skb. That is not
  "bytes on a 1450-MTU wire".
- Per frame: Ethernet 14 + IPv4 20 + TCP 32 (with timestamps) = 66 bytes. A SYN is 74.
  An ARP frame is 42.
  - Example, 1 KB A to B, 1404 bytes in 6 frames:
    SYN 74 + ACK 66 + data 1090 + FIN 66 + ACK 66 + ARP 42.

## Results (`results/tally-test-*.txt`)

Tally's delta equals the sysfs delta, in bytes and packets, on both taps, in both
directions, for N = 1 KB, 1 MB and 100 MB.

| N | direction | Tally sent = sysfs rx | frames | overhead |
|---|---|---|---|---|
| 1 KB | A→B | 1404 | 6 | 380 |
| 1 MB | A→B | 1056372 | 118 | 7796 |
| 100 MB | A→B | 106300372 | 21860 | 1442772 |
| 100 MB | B→A | 106295022 | 21779 | 1437422 |

In one 100 MB A→B run, B's tap received 1 frame (70 bytes) fewer than A's tap sent.
- Each tap's own Tally count still equals its own sysfs count.
- So the frame left A and virtax's programs did not deliver it to B: it was answered
  or dropped on the way.
- Tally counts it as sent because it runs before `at_the_machine`, as intended.
- The frame was not identified, because there was no packet capture tool on the host.

## Open issue from the spike: the 1 MB download timeout

Not virtax. The test URL `http://speedtest.tele2.net/1MB.zip` gets 0 bytes after
20 s from the WSL host itself too (curl, code 000). From the guest,
`https://proof.ovh.net/files/1Mb.dat` downloads 1048576 bytes fine, and 100 MB
guest-to-guest transfers work. The remote server was down or blocked.

## Other findings

- WSL stops the whole Ubuntu instance about 15 s after the last `wsl` command
  exits. The kernel stays up.
  - This takes the virtax services down with it, clears /tmp, and drops every
    bpffs pin, Tally's included.
  - virtax brings the machines back on the next start, with new tap ifindexes.
  - Keep a session open (`wsl -d Ubuntu -e sleep infinity`) while virtax or tallyd must run.
  - This is a WSL behaviour, not a virtax bug.
- On those restarts the worker logged `Invalid argument (os error 22)` once per
  machine, then retried and succeeded 5 s later.
- The guest cannot open TCP connections to the host's own addresses
  (10.64.0.1, 172.22.61.39). Guest to guest on one network works, and so does the
  ingress path (a public port, reached from Windows).
