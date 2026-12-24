# Tally

Counts every byte each virtax machine sends and receives, from the kernel.

- `bpf/tally.bpf.c`: two TCX programs. `tally_sent` sits on a machine tap's ingress
  (frames the guest sent), `tally_recv` on its egress (frames the guest received).
  Each adds `skb->len` and one packet to a per-CPU hash keyed by ifindex, never
  touches the packet, and returns `TCX_NEXT`.
- `tallyd/`: the loader (Rust, aya). Finds `virtax-x*` taps, attaches both programs
  as separate TCX links placed first on each tap, pins them under `/sys/fs/bpf/tally`,
  maps taps to machine IDs and prints one JSON line a second.
- `tests/tally-test`: exact-byte test against the kernel's own tap counters.

The BPF side is written in C and built with clang (`-target bpf`), and aya loads the
object. This is the fallback from the plan, chosen because bpf-linker needs a full
LLVM build and the build machine has very little RAM.

## Use (as root)

    cargo build --release
    tallyd            # attach, follow new and removed taps, print JSON every second
    tallyd attach     # attach to the taps present now, then exit
    tallyd once       # one JSON snapshot from the pinned maps
    tallyd detach     # stop tallyd, remove every Tally link and pin

Output per machine: `machine_id`, `tap`, `ifindex`, `vmm_pid`, `sent_bytes`,
`sent_packets`, `recv_bytes`, `recv_packets`. The daemon also writes the latest line
to `/run/tally/stats.json`.

Tap to machine: `/var/lib/virtax/worker/held.json` (the worker's own record of the
taps each machine holds). `vmm_pid` comes from the `iff:` line in the VMM's
`/proc/<pid>/fdinfo`.

Removing Tally (`tallyd detach`) leaves virtax exactly as it was: Tally never
changes virtax's programs, maps, pins or services.
