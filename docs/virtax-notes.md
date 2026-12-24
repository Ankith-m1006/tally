# virtax notes: machines hang when the disk segment pool reaches its reserve

This was seen while soak-testing Tally. Nothing has been reported upstream: whether to
report it is Ankith's call. Tally does not change virtax in any way.

## Setup

- virtax 0.1.19, single node in WSL2. Kernel 6.18.71 (`6.18.71-virtax-wsl2`). WSL has
  4.9 GB of memory.
- Machines from `vx disk from-image` (nginx:alpine and alpine:3.21), with 128 or
  256 MiB of memory.
- Hosts were made with `vx host create … --wakes`.
- Hibernation was asked for by Tally through the API, after 60 s without traffic.

## Steps

1. Create about 10 machines, two of them nginx behind waking hosts (web, web2).
2. Make the two web machines hibernate and wake again and again. One request every
   100 s did it here, with hibernation after 60 s idle.
3. After about 25 hibernate/wake cycles each (roughly 07:00 to 07:48 UTC on
   2026-12-24), the worker starts refusing disk segments.

## What is seen

The worker log (`journalctl -u virtax-worker`) shows the first refusal at
`2026-12-24T07:48:23Z`:

```
WARN virtax_worker::link: no segment granted question=82652 layer=disk layer
lyr_e470e5033137e01ef14e refused=the pool has 192 segments free and keeps 192 for
what is new: a disk that exists already waits for room
```

The worker repeated this about twice a second (6 129 lines in all) until machines were
removed. What follows from it:

- Each hibernate leaves another layer under the machine's disk. In
  `/var/lib/virtax/worker/held.json`, web and web2 had 7 and 6 entries under their
  region.
- The two machines stopped serving: requests through their hosts gave `502` after a
  10 s timeout. `vx machine list` still showed them `running`.
- A hibernate was refused with `the machine cannot do this in the phase it is in`.
- Their VMMs used no CPU. Frames sent to them stayed in the tap's queue, so the tap's tx
  counter stopped while frames kept arriving.
- No cluster events came for those machines after about 07:51.
- `virtax-worker` used 200 to 240 % CPU while refusing.

## What brought it back

Removing 7 machines with their disks (`vx machine remove … --disks all`) freed
segments. web then hibernated cleanly the next time it was idle. Nothing was restarted.

## Open questions for upstream

- Is a layer per hibernate meant to accumulate? If so, when are layers merged or freed?
- A machine that waits for room still reports `running`. A phase such as "waiting for
  disk" would let tools like Tally avoid billing it as running.
- How big is the pool, and can it be set?
