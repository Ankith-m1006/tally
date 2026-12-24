//! tallyd: meters every virtax machine: network bytes, CPU time, and billable
//! running time, and puts opted-in idle machines to sleep.
//!
//! tallyd [run]     attach to every tap, follow taps, cluster events and CPU,
//!                  write /run/tally/stats.json each second, hibernate idle
//!                  opted-in machines
//! tallyd attach    attach to every tap present now, then exit
//! tallyd once      one JSON snapshot of the raw per-tap kernel counters
//! tallyd status    the daemon's latest per-machine line (/run/tally/stats.json)
//! tallyd detach    stop a running tallyd, remove all of Tally's links and pins
//!
//! Tally never touches virtax's own programs, maps or pins: its links are
//! separate TCX links pinned under /sys/fs/bpf/tally.

mod config;
mod cpu;
mod ledger;
mod vx;
mod http;
mod invoice;

use anyhow::{bail, Context, Result};
use aya::{
    maps::{Map, MapData, PerCpuHashMap, PerCpuValues},
    programs::{links::FdLink, tc::TcAttachOptions, LinkOrder, SchedClassifier, TcAttachType},
    Ebpf, EbpfLoader,
};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fs,
    path::Path,
    sync::mpsc,
    time::{Duration, Instant},
};

const PIN_DIR: &str = "/sys/fs/bpf/tally";
const RUN_DIR: &str = "/run/tally";
const HELD: &str = "/var/lib/virtax/worker/held.json";
const TAP_PREFIX: &str = "virtax-x";
/// `tally reset` leaves a request here; the daemon carries it out at its next tick.
const RESET_REQ: &str = "/run/tally/reset.json";

static BPF_OBJ: &[u8] = aya::include_bytes_aligned!(concat!(env!("OUT_DIR"), "/tally.bpf.o"));

#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
struct Counts {
    bytes: u64,
    packets: u64,
}
unsafe impl aya::Pod for Counts {}

fn main() -> Result<()> {
    let cmd = std::env::args().nth(1).unwrap_or_else(|| "run".into());
    match cmd.as_str() {
        "run" => run(),
        "attach" => {
            let mut bpf = load()?;
            let (new, _) = sync_taps(&mut bpf)?;
            eprintln!("tallyd: attached to {} new tap(s)", new.len());
            Ok(())
        }
        "once" => {
            println!("{}", snapshot()?);
            Ok(())
        }
        "status" => {
            print!("{}", fs::read_to_string(format!("{RUN_DIR}/stats.json")).context("no stats: is tallyd running?")?);
            Ok(())
        }
        "detach" => detach(),
        "invoice" => invoice_cmd(),
        "reset" => reset_cmd(),
        _ => bail!(
            "usage: tallyd [run|attach|once|status|detach|invoice [--from T] [--to T] [--machine ID|NAME] [--json]|reset --all --reason TEXT]"
        ),
    }
}

// ---------------------------------------------------------------- BPF and taps

/// Load the BPF object; maps are pinned by name under PIN_DIR and reused if present.
fn load() -> Result<Ebpf> {
    fs::create_dir_all(PIN_DIR).with_context(|| format!("create {PIN_DIR}"))?;
    let mut bpf = EbpfLoader::new().map_pin_path(PIN_DIR).load(BPF_OBJ).context("load BPF object")?;
    for name in ["tally_sent", "tally_recv"] {
        let prog: &mut SchedClassifier = bpf.program_mut(name).context(name)?.try_into()?;
        prog.load().with_context(|| format!("load {name}"))?;
    }
    Ok(bpf)
}

/// Taps present now: name -> ifindex.
fn taps() -> BTreeMap<String, u32> {
    let mut out = BTreeMap::new();
    if let Ok(dir) = fs::read_dir("/sys/class/net") {
        for e in dir.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if !name.starts_with(TAP_PREFIX) {
                continue;
            }
            if let Ok(s) = fs::read_to_string(format!("/sys/class/net/{name}/ifindex")) {
                if let Ok(i) = s.trim().parse() {
                    out.insert(name, i);
                }
            }
        }
    }
    out
}

fn pin_path(tap: &str, ifindex: u32, dir: &str) -> String {
    format!("{PIN_DIR}/link-{tap}-{ifindex}-{dir}")
}

fn sum_values(v: &PerCpuValues<Counts>) -> Counts {
    let mut c = Counts::default();
    for x in v.iter() {
        c.bytes += x.bytes;
        c.packets += x.packets;
    }
    c
}

/// A tap that went away, with the last counts its map entries held.
struct Gone {
    ifindex: u32,
    sent: Counts,
    recv: Counts,
}

/// Attach to taps that have no link yet; drop pins and map entries of taps
/// that are gone, handing back their final counts.
fn sync_taps(bpf: &mut Ebpf) -> Result<(Vec<Seed>, Vec<Gone>)> {
    let now = taps();
    let mut gone: BTreeMap<u32, Gone> = BTreeMap::new();
    if let Ok(dir) = fs::read_dir(PIN_DIR) {
        for e in dir.flatten() {
            let f = e.file_name().to_string_lossy().into_owned();
            let Some(rest) = f.strip_prefix("link-") else { continue };
            let mut parts = rest.rsplitn(3, '-');
            let (_dir, idx, tap) = (parts.next(), parts.next(), parts.next());
            let (Some(idx), Some(tap)) = (idx.and_then(|s| s.parse::<u32>().ok()), tap) else { continue };
            if now.get(tap) == Some(&idx) {
                continue;
            }
            let _ = fs::remove_file(e.path());
            if !gone.contains_key(&idx) {
                let mut g = Gone { ifindex: idx, sent: Counts::default(), recv: Counts::default() };
                for (m, slot) in [("TALLY_SENT", 0), ("TALLY_RECV", 1)] {
                    if let Some(map) = bpf.map_mut(m) {
                        if let Ok(mut h) = PerCpuHashMap::<_, u32, Counts>::try_from(map) {
                            if let Ok(v) = h.get(&idx, 0) {
                                if slot == 0 { g.sent = sum_values(&v) } else { g.recv = sum_values(&v) }
                            }
                            let _ = h.remove(&idx);
                        }
                    }
                }
                eprintln!("tallyd: tap {tap} (ifindex {idx}) is gone: final sent {} B, recv {} B", g.sent.bytes, g.recv.bytes);
                gone.insert(idx, g);
            }
        }
    }
    let mut attached = Vec::new();
    for (tap, &idx) in &now {
        let mut new = false;
        for (prog_name, kind, dir, map_name) in [
            ("tally_sent", TcAttachType::Ingress, "sent", "TALLY_SENT"),
            ("tally_recv", TcAttachType::Egress, "recv", "TALLY_RECV"),
        ] {
            let pin = pin_path(tap, idx, dir);
            if Path::new(&pin).exists() {
                continue;
            }
            // A reused ifindex must start from zero.
            let ncpu = aya::util::nr_cpus().map_err(|(m, e)| anyhow::anyhow!("{m}: {e}"))?;
            {
                let map = bpf.map_mut(map_name).context(map_name)?;
                let mut h = PerCpuHashMap::<_, u32, Counts>::try_from(map)?;
                h.insert(idx, PerCpuValues::try_from(vec![Counts::default(); ncpu])?, 0)?;
            }
            let prog: &mut SchedClassifier = bpf.program_mut(prog_name).context(prog_name)?.try_into()?;
            let id = prog
                .attach_with_options(tap, kind, TcAttachOptions::TcxOrder(LinkOrder::first()))
                .with_context(|| format!("attach {prog_name} to {tap}"))?;
            let link: FdLink = prog.take_link(id)?.try_into().context("TCX link to FdLink")?;
            link.pin(&pin).with_context(|| format!("pin {pin}"))?;
            new = true;
        }
        if new {
            // What crossed the tap before our links were in place: the tap's own
            // kernel counters (which equal Tally's, see milestone 1) minus what
            // Tally has counted, read with no traffic in between.
            let mut seed = Seed { ifindex: idx, sent: Counts::default(), recv: Counts::default() };
            for _ in 0..20 {
                let b1 = bpf_counts(bpf, idx);
                let (rx, tx) = (sysfs(tap, "rx"), sysfs(tap, "tx"));
                let b2 = bpf_counts(bpf, idx);
                if let (Some(rx), Some(tx)) = (rx, tx) {
                    if b1.0.packets == b2.0.packets && b1.1.packets == b2.1.packets {
                        seed.sent = Counts { bytes: rx.bytes.saturating_sub(b1.0.bytes), packets: rx.packets.saturating_sub(b1.0.packets) };
                        seed.recv = Counts { bytes: tx.bytes.saturating_sub(b1.1.bytes), packets: tx.packets.saturating_sub(b1.1.packets) };
                        break;
                    }
                }
            }
            attached.push(seed);
            eprintln!(
                "tallyd: attached to {tap} (ifindex {idx}); before attach it had sent {} B and received {} B",
                seed.sent.bytes, seed.recv.bytes
            );
        }
    }
    Ok((attached, gone.into_values().collect()))
}

/// Traffic a tap carried before Tally's links were attached to it.
#[derive(Clone, Copy, Debug)]
struct Seed {
    ifindex: u32,
    sent: Counts,
    recv: Counts,
}

fn bpf_counts(bpf: &mut Ebpf, idx: u32) -> (Counts, Counts) {
    let mut out = (Counts::default(), Counts::default());
    for (m, slot) in [("TALLY_SENT", 0), ("TALLY_RECV", 1)] {
        if let Some(map) = bpf.map_mut(m) {
            if let Ok(h) = PerCpuHashMap::<_, u32, Counts>::try_from(map) {
                if let Ok(v) = h.get(&idx, 0) {
                    if slot == 0 { out.0 = sum_values(&v) } else { out.1 = sum_values(&v) }
                }
            }
        }
    }
    out
}

/// A tap's own counters, dir "rx" (sent by the guest) or "tx" (received by it).
fn sysfs(tap: &str, dir: &str) -> Option<Counts> {
    let r = |f: &str| fs::read_to_string(format!("/sys/class/net/{tap}/statistics/{dir}_{f}")).ok()?.trim().parse::<u64>().ok();
    Some(Counts { bytes: r("bytes")?, packets: r("packets")? })
}

/// tap -> machine id, from the worker's own record of what it holds.
fn machines_by_tap() -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let Ok(s) = fs::read_to_string(HELD) else { return out };
    let Ok(v) = serde_json::from_str::<Value>(&s) else { return out };
    if let Some(obj) = v.as_object() {
        for (machine, held) in obj {
            for t in held.get("taps").and_then(|t| t.as_array()).into_iter().flatten() {
                if let Some(t) = t.as_str() {
                    out.insert(t.to_string(), machine.clone());
                }
            }
        }
    }
    out
}

/// tap -> pid of the virtax-vmm that holds it open (fdinfo "iff:" line).
fn vmm_by_tap() -> BTreeMap<String, u32> {
    let mut out = BTreeMap::new();
    let Ok(procs) = fs::read_dir("/proc") else { return out };
    for p in procs.flatten() {
        let Ok(pid) = p.file_name().to_string_lossy().parse::<u32>() else { continue };
        if fs::read_to_string(format!("/proc/{pid}/comm")).map(|c| c.trim() != "virtax-vmm").unwrap_or(true) {
            continue;
        }
        let Ok(fds) = fs::read_dir(format!("/proc/{pid}/fdinfo")) else { continue };
        for fd in fds.flatten() {
            if let Ok(info) = fs::read_to_string(fd.path()) {
                for line in info.lines() {
                    if let Some(t) = line.strip_prefix("iff:") {
                        out.insert(t.trim().to_string(), pid);
                    }
                }
            }
        }
    }
    out
}

fn open_pinned(name: &str) -> Result<PerCpuHashMap<MapData, u32, Counts>> {
    let data = MapData::from_pin(format!("{PIN_DIR}/{name}")).with_context(|| format!("open pinned map {name}"))?;
    Ok(PerCpuHashMap::try_from(Map::PerCpuHashMap(data))?)
}

fn sum(map: &PerCpuHashMap<MapData, u32, Counts>, idx: u32) -> Counts {
    map.get(&idx, 0).map(|v| sum_values(&v)).unwrap_or_default()
}

/// One JSON line of the raw kernel counters of every tap that has a Tally link.
fn snapshot() -> Result<String> {
    let sent = open_pinned("TALLY_SENT")?;
    let recv = open_pinned("TALLY_RECV")?;
    let machines = machines_by_tap();
    let vmms = vmm_by_tap();
    let mut rows = Vec::new();
    for (tap, idx) in taps() {
        if !Path::new(&pin_path(&tap, idx, "sent")).exists() {
            continue;
        }
        let (s, r) = (sum(&sent, idx), sum(&recv, idx));
        rows.push(json!({
            "machine_id": machines.get(&tap), "tap": tap, "ifindex": idx, "vmm_pid": vmms.get(&tap),
            "sent_bytes": s.bytes, "sent_packets": s.packets, "recv_bytes": r.bytes, "recv_packets": r.packets,
        }));
    }
    Ok(json!({ "time": ledger::now(), "machines": rows }).to_string())
}

// ---------------------------------------------------------------- netlink

/// A netlink socket that becomes readable whenever a link is added or removed.
fn link_watch() -> Result<i32> {
    unsafe {
        let fd = libc::socket(libc::AF_NETLINK, libc::SOCK_RAW | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK, libc::NETLINK_ROUTE);
        if fd < 0 {
            bail!("netlink socket: {}", std::io::Error::last_os_error());
        }
        let mut sa: libc::sockaddr_nl = std::mem::zeroed();
        sa.nl_family = libc::AF_NETLINK as u16;
        sa.nl_groups = libc::RTMGRP_LINK as u32;
        if libc::bind(fd, &sa as *const _ as *const libc::sockaddr, std::mem::size_of::<libc::sockaddr_nl>() as u32) < 0 {
            bail!("netlink bind: {}", std::io::Error::last_os_error());
        }
        Ok(fd)
    }
}

/// Wait up to `ms` for link events; true if any arrived (the socket is drained).
/// A link deletion carries the device's final counters (IFLA_STATS64): the tx
/// ones of a deleted tap go into `final_tx`, so the last bytes the guest read
/// before its tap went away are counted exactly.
fn wait_links(fd: i32, ms: i32, final_tx: &mut BTreeMap<u32, Counts>) -> bool {
    let mut pfd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
    let n = unsafe { libc::poll(&mut pfd, 1, ms) };
    if n <= 0 {
        return false;
    }
    let mut buf = vec![0u8; 65536];
    loop {
        let got = unsafe { libc::recv(fd, buf.as_mut_ptr() as *mut _, buf.len(), 0) };
        if got <= 0 {
            break;
        }
        for (idx, c) in dellink_tx(&buf[..got as usize]) {
            eprintln!("tallyd: link {idx} deleted; its tx counters were {} B, {} packets", c.bytes, c.packets);
            final_tx.insert(idx, c);
        }
    }
    true
}

/// (ifindex, tx counters) of every RTM_DELLINK message in one netlink datagram.
fn dellink_tx(b: &[u8]) -> Vec<(u32, Counts)> {
    const RTM_DELLINK: u16 = 17;
    const IFLA_STATS64: u16 = 23;
    let u16_at = |o: usize| u16::from_ne_bytes([b[o], b[o + 1]]);
    let u32_at = |o: usize| u32::from_ne_bytes(b[o..o + 4].try_into().unwrap());
    let u64_at = |o: usize| u64::from_ne_bytes(b[o..o + 8].try_into().unwrap());
    let mut out = Vec::new();
    let mut off = 0;
    while off + 16 <= b.len() {
        let len = u32_at(off) as usize;
        if len < 16 || off + len > b.len() {
            break;
        }
        if u16_at(off + 4) == RTM_DELLINK && len >= 32 {
            let idx = u32_at(off + 16 + 4);
            let mut a = off + 32;
            while a + 4 <= off + len {
                let alen = u16_at(a) as usize;
                if alen < 4 || a + alen > off + len {
                    break;
                }
                // rtnl_link_stats64: rx_packets, tx_packets, rx_bytes, tx_bytes, ...
                if u16_at(a + 2) & 0x3fff == IFLA_STATS64 && alen >= 4 + 32 {
                    out.push((idx, Counts { packets: u64_at(a + 4 + 8), bytes: u64_at(a + 4 + 24) }));
                }
                a += (alen + 3) & !3;
            }
        }
        off += (len + 3) & !3;
    }
    out
}

// ---------------------------------------------------------------- per-machine state

/// Network totals of one machine over all the taps it has had.
///
/// - sent (`sb`/`sp`): frames the guest wrote into its tap: TCX ingress, which
///   equals the tap's rx counters.
/// - offered (`ob`/`op`): frames the host handed to the tap for the guest: TCX
///   egress. Counted when they enter the tap's queue.
/// - received (`rb`/`rp`): frames the guest actually took off the tap: the tap's
///   tx counters, which the kernel bumps in tun_put_user as the VMM reads each
///   one. This is what is billed. Offered minus received is what was dropped or
///   left in the queue: a hung guest takes nothing.
#[derive(Clone, Copy, Default, Debug)]
struct Net {
    sb: u64,
    sp: u64,
    rb: u64,
    rp: u64,
    ob: u64,
    op: u64,
}

impl Net {
    /// Add sent and offered counts (the two BPF counters).
    fn add(&mut self, s: Counts, offered: Counts) {
        self.sb += s.bytes;
        self.sp += s.packets;
        self.ob += offered.bytes;
        self.op += offered.packets;
    }
    fn with(self, s: Counts, offered: Counts) -> Net {
        let mut n = self;
        n.add(s, offered);
        n
    }
    /// Add received (delivered) counts.
    fn deliver(&mut self, r: Counts) {
        self.rb += r.bytes;
        self.rp += r.packets;
    }
    fn plus(self, o: Net) -> Net {
        Net { sb: self.sb + o.sb, sp: self.sp + o.sp, rb: self.rb + o.rb, rp: self.rp + o.rp, ob: self.ob + o.ob, op: self.op + o.op }
    }
    /// Field by field, never below zero.
    fn minus(self, o: Net) -> Net {
        let d = |a: u64, b: u64| a.saturating_sub(b);
        Net { sb: d(self.sb, o.sb), sp: d(self.sp, o.sp), rb: d(self.rb, o.rb), rp: d(self.rp, o.rp), ob: d(self.ob, o.ob), op: d(self.op, o.op) }
    }
    /// Bytes in both directions, for the idle detector (offered: what the host tried).
    fn total_bytes(&self) -> u64 {
        self.sb + self.ob
    }
}

fn sub_counts(a: Counts, b: Counts) -> Counts {
    Counts { bytes: a.bytes.saturating_sub(b.bytes), packets: a.packets.saturating_sub(b.packets) }
}

#[derive(Default, Debug)]
struct Meter {
    /// Totals of taps and VMMs that are gone.
    net_done: Net,
    cpu_done: cpu::Cpu,
    /// The live tap (ifindex) and its counts, and the live VMM and its CPU.
    live_ifindex: Option<u32>,
    live_net: Net,
    live_pid: Option<u32>,
    live_cpu: cpu::Cpu,
    /// (when, total bytes) samples for the idle window.
    samples: VecDeque<(Instant, u64)>,
    /// Since when the machine has been up on its current tap.
    awake_since: Option<Instant>,
    hibernate_asked: bool,
    /// After a refused hibernate, no new try before this (60 s, doubling to 15 min).
    hib_not_before: Option<Instant>,
    hib_failures: u32,
    /// What the live tap carried before Tally attached to it (part of live_net).
    live_seed: Net,
    /// The live tap's name (with live_ifindex, to know the same tap again).
    live_tap: String,
    /// The part of the live tap's tx counters already counted elsewhere (before
    /// a re-attach): received on this tap = tx counters minus this.
    live_tx_base: Counts,
    /// Sent and offered on the live tap that were counted in earlier attaches
    /// to it (already in net_done). With live_net, all Tally has counted on it.
    live_base: Net,
    /// Totals at the last `tally reset`: what is shown and billed is the total
    /// minus these.
    zero_net: Net,
    zero_cpu: cpu::Cpu,
}

fn state_path(cfg: &config::Config) -> String {
    format!("{}/meters.json", cfg.state_dir)
}

fn net_json(n: Net) -> Value {
    json!([n.sb, n.sp, n.rb, n.rp, n.ob, n.op])
}
fn net_from(v: &Value) -> Net {
    let g = |i: usize| v.get(i).and_then(|x| x.as_u64()).unwrap_or(0);
    let mut n = Net { sb: g(0), sp: g(1), rb: g(2), rp: g(3), ob: g(4), op: g(5) };
    if v.as_array().is_some_and(|a| a.len() < 6) {
        // Saved before milestone 4, when the received count was the TCX egress one.
        n.ob = n.rb;
        n.op = n.rp;
    }
    n
}
fn counts_json(c: Counts) -> Value {
    json!([c.bytes, c.packets])
}
fn counts_from(v: &Value) -> Counts {
    let g = |i: usize| v.get(i).and_then(|x| x.as_u64()).unwrap_or(0);
    Counts { bytes: g(0), packets: g(1) }
}
fn cpu_json(c: cpu::Cpu) -> Value {
    json!([c.vmm_us, c.vcpu_us, c.vcpu_sched_us])
}
fn cpu_from(v: &Value) -> cpu::Cpu {
    let g = |i: usize| v.get(i).and_then(|x| x.as_u64()).unwrap_or(0);
    cpu::Cpu { vmm_us: g(0), vcpu_us: g(1), vcpu_sched_us: g(2) }
}

fn save_meters(cfg: &config::Config, meters: &BTreeMap<String, Meter>) -> Result<()> {
    let mut o = serde_json::Map::new();
    for (id, m) in meters {
        o.insert(
            id.clone(),
            json!({
                "net_done": net_json(m.net_done), "cpu_done": cpu_json(m.cpu_done),
                "live_ifindex": m.live_ifindex, "live_tap": m.live_tap, "live_net": net_json(m.live_net), "live_seed": net_json(m.live_seed),
                "live_pid": m.live_pid, "live_cpu": cpu_json(m.live_cpu),
                "live_tx_base": counts_json(m.live_tx_base), "live_base": net_json(m.live_base),
                "zero_net": net_json(m.zero_net), "zero_cpu": cpu_json(m.zero_cpu),
            }),
        );
    }
    o.insert("_saved_at".into(), json!(ledger::now()));
    o.insert("_instance".into(), json!(instance_start()));
    let p = state_path(cfg);
    let tmp = format!("{p}.tmp");
    fs::write(&tmp, Value::Object(o).to_string())?;
    fs::rename(&tmp, &p)?;
    Ok(())
}

/// Rebuild meters after a restart. A live tap whose Tally link is still pinned
/// keeps counting in the kernel, so it stays live; one whose pin is gone (the
/// WSL instance restarted) is closed out with its last saved counts. The same
/// for a VMM that is still running or gone.
///
/// Also returns, per ifindex, what Tally had already counted on a tap that is
/// still there but lost its links (`tallyd detach`, then a start, in the same
/// instance). When Tally attaches to it again, only the traffic beyond that is
/// new: without this, the tap's whole history was counted a second time.
fn load_meters(cfg: &config::Config) -> (BTreeMap<String, Meter>, BTreeMap<u32, Net>) {
    let mut out = BTreeMap::new();
    let mut prior = BTreeMap::new();
    let Ok(s) = fs::read_to_string(state_path(cfg)) else { return (out, prior) };
    let Ok(Value::Object(o)) = serde_json::from_str::<Value>(&s) else { return (out, prior) };
    let same_instance = match (o.get("_instance").and_then(|v| v.as_f64()), instance_start()) {
        (Some(a), Some(b)) => (a - b).abs() < 1.0,
        _ => false,
    };
    let now_taps = taps();
    let pinned: BTreeSet<u32> = taps()
        .into_iter()
        .filter(|(t, i)| Path::new(&pin_path(t, *i, "sent")).exists())
        .map(|(_, i)| i)
        .collect();
    for (id, v) in o {
        if id.starts_with('_') {
            continue;
        }
        let mut m = Meter {
            net_done: net_from(&v["net_done"]),
            cpu_done: cpu_from(&v["cpu_done"]),
            zero_net: net_from(&v["zero_net"]),
            zero_cpu: cpu_from(&v["zero_cpu"]),
            ..Default::default()
        };
        let live_if = v["live_ifindex"].as_u64().map(|x| x as u32);
        let live_net = net_from(&v["live_net"]);
        match live_if {
            Some(i) if pinned.contains(&i) => {
                m.live_ifindex = Some(i);
                m.live_tap = v["live_tap"].as_str().unwrap_or("").to_string();
                m.live_seed = net_from(&v["live_seed"]);
                m.live_tx_base = counts_from(&v["live_tx_base"]);
                m.live_base = net_from(&v["live_base"]);
                m.live_net = live_net;
            }
            _ => {
                m.net_done = m.net_done.plus(live_net);
                let tap = v["live_tap"].as_str().unwrap_or("");
                if let Some(i) = live_if {
                    if same_instance && !tap.is_empty() && now_taps.get(tap) == Some(&i) {
                        // Everything counted on this tap, over every attach to it:
                        // sent and offered from all attaches, received up to the
                        // last tx reading.
                        let base = net_from(&v["live_base"]);
                        let txb = counts_from(&v["live_tx_base"]);
                        let mut all = live_net.plus(base);
                        all.rb = live_net.rb + txb.bytes;
                        all.rp = live_net.rp + txb.packets;
                        prior.insert(i, all);
                    }
                }
            }
        }
        let live_pid = v["live_pid"].as_u64().map(|x| x as u32);
        let live_cpu = cpu_from(&v["live_cpu"]);
        match live_pid {
            Some(p) if fs::read_to_string(format!("/proc/{p}/comm")).is_ok_and(|c| c.trim() == "virtax-vmm") => m.live_pid = Some(p),
            _ => m.cpu_done += live_cpu,
        }
        out.insert(id, m);
    }
    (out, prior)
}

// ---------------------------------------------------------------- the daemon

fn run() -> Result<()> {
    let cfg = config::Config::load();
    fs::create_dir_all(RUN_DIR)?;
    fs::create_dir_all(&cfg.state_dir)?;
    fs::write(format!("{RUN_DIR}/tallyd.pid"), std::process::id().to_string())?;

    let last_beat = fs::read_to_string(state_path(&cfg))
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| v["_saved_at"].as_f64());
    let (mut meters, mut prior) = load_meters(&cfg);
    let mut bpf = load()?;
    let nl = link_watch()?;
    let mut ledger = ledger::Ledger::open(&cfg.state_dir)?;
    // The whole instance (WSL) was down since tallyd last saved: every virtax
    // service and VMM was down with it, though the cluster records no phase
    // change. Mark that time as not running. A crash of tallyd alone is not a
    // gap: the machines ran on.
    if let (Some(beat), Some(up)) = (last_beat, instance_start()) {
        if up > beat {
            let ids: Vec<String> = ledger.changes.keys().cloned().collect();
            for id in ids {
                if ledger.last_phase(&id) == Some("running") {
                    ledger.node_gap(&id, beat, ledger::now())?;
                    eprintln!("tallyd: node was down {:.1} s; {id} not billed for it", up - beat);
                }
            }
        }
    }
    eprintln!(
        "tallyd: started; idle_after_secs={} idle_threshold_bytes={} sleep_label={} ledger resumes after {:?}",
        cfg.idle_after_secs, cfg.idle_threshold_bytes, cfg.sleep_label, ledger.last_at
    );
    let (ev_tx, ev_rx) = mpsc::channel();
    vx::follow_events(cfg.clone(), ledger.last_at, ev_tx);
    let (hib_tx, hib_rx) = mpsc::channel::<(String, Result<String>)>();

    let mut machines: BTreeMap<String, vx::MachineInfo> = BTreeMap::new();
    let mut mismatch: BTreeMap<String, u32> = BTreeMap::new();
    let mut tap_owner: BTreeMap<u32, String> = BTreeMap::new();
    let mut seeds: BTreeMap<u32, Seed> = BTreeMap::new();
    // Per live tap: (base, last tx reading); received = last - base.
    let mut tx_track: BTreeMap<u32, (Counts, Counts)> = BTreeMap::new();
    for m in meters.values() {
        if let Some(i) = m.live_ifindex {
            tx_track.insert(i, (m.live_tx_base, Counts { bytes: m.live_tx_base.bytes + m.live_net.rb, packets: m.live_tx_base.packets + m.live_net.rp }));
        }
    }
    // Per re-attached tap: sent and offered counted on it before (see Meter::live_base).
    let mut bases: BTreeMap<u32, Net> = BTreeMap::new();
    // Tx counters of taps at deletion, from RTM_DELLINK (IFLA_STATS64).
    let mut final_tx: BTreeMap<u32, Counts> = BTreeMap::new();
    let mut last_list = Instant::now() - Duration::from_secs(60);
    let mut dirty_taps = true;
    let tick = Duration::from_secs(1);
    let mut next = Instant::now();
    let hist: http::History = Default::default();
    http::serve(cfg.clone(), hist.clone());
    let mut last_sample = Instant::now() - Duration::from_secs(60);
    let sel = cfg.sleep_label.split_once('=').map(|(k, v)| (k.to_string(), v.to_string()));

    loop {
        let left = next.saturating_duration_since(Instant::now()).as_millis() as i32;
        if wait_links(nl, left, &mut final_tx) {
            dirty_taps = true;
        }

        // Taps: attach new ones at once (not at the next tick), close out gone
        // ones into their machine's totals.
        if dirty_taps {
            dirty_taps = false;
            match sync_taps(&mut bpf) {
                Ok((new, gone)) => {
                    let owners = if new.is_empty() { BTreeMap::new() } else { machines_by_tap() };
                    let idx_tap: BTreeMap<u32, String> = taps().into_iter().map(|(t, i)| (i, t)).collect();
                    for mut s in new {
                        let mut base = Counts::default();
                        if let Some(p) = prior.remove(&s.ifindex) {
                            eprintln!(
                                "tallyd: ifindex {}: {} B sent, {} B offered and {} B received were counted before the links were lost",
                                s.ifindex, p.sb, p.ob, p.rb
                            );
                            s.sent = sub_counts(s.sent, Counts { bytes: p.sb, packets: p.sp });
                            s.recv = sub_counts(s.recv, Counts { bytes: p.ob, packets: p.op });
                            base = Counts { bytes: p.rb, packets: p.rp };
                            bases.insert(s.ifindex, Net { sb: p.sb, sp: p.sp, ob: p.ob, op: p.op, ..Default::default() });
                        }
                        tx_track.insert(s.ifindex, (base, base));
                        if let Some(id) = idx_tap.get(&s.ifindex).and_then(|t| owners.get(t)) {
                            tap_owner.insert(s.ifindex, id.clone());
                        }
                        seeds.insert(s.ifindex, s);
                    }
                    // The tap can leave sysfs a moment before its RTM_DELLINK (with its
                    // final counters) is read: wait for it, up to half a second.
                    let deadline = Instant::now() + Duration::from_millis(500);
                    while gone.iter().any(|g| !final_tx.contains_key(&g.ifindex)) && Instant::now() < deadline {
                        let ms = deadline.saturating_duration_since(Instant::now()).as_millis() as i32;
                        wait_links(nl, ms.max(1), &mut final_tx);
                    }
                    for g in gone {
                        let seed = seeds.remove(&g.ifindex);
                        // Received on the tap: its tx counters at deletion (from the
                        // netlink message), else the last reading, minus its base.
                        let track = tx_track.remove(&g.ifindex);
                        let fin = final_tx.remove(&g.ifindex);
                        let delivered = match (track, fin) {
                            (Some((base, _)), Some(f)) => sub_counts(f, base),
                            (Some((base, last)), None) => sub_counts(last, base),
                            (None, Some(f)) => f,
                            (None, None) => Counts::default(),
                        };
                        if let Some(id) = tap_owner.remove(&g.ifindex) {
                            eprintln!(
                                "tallyd: ifindex {}: received {} B ({})",
                                g.ifindex,
                                delivered.bytes,
                                if fin.is_some() { "tx counters at deletion" } else { "last tx reading" }
                            );
                            let m = meters.entry(id).or_default();
                            m.net_done.add(g.sent, g.recv);
                            m.net_done.deliver(delivered);
                            match seed {
                                Some(s) => m.net_done.add(s.sent, s.recv),
                                // Seed from before a tallyd restart, kept in the meter.
                                None if m.live_ifindex == Some(g.ifindex) => m.net_done = m.net_done.plus(m.live_seed),
                                None => {}
                            }
                            if m.live_ifindex == Some(g.ifindex) {
                                m.live_ifindex = None;
                                m.live_net = Net::default();
                                m.live_seed = Net::default();
                            }
                        }
                    }
                }
                Err(e) => eprintln!("tallyd: {e:#}"),
            }
        }
        if Instant::now() < next {
            continue;
        }
        next += tick;

        // Cluster events -> ledger.
        while let Ok(ev) = ev_rx.try_recv() {
            match ledger.cluster_change(ev.at, &ev.time, &ev.machine, &ev.from, &ev.to) {
                Ok(true) => {
                    if let Some(m) = machines.get_mut(&ev.machine) {
                        m.phase = ev.to.clone();
                    }
                    let mt = meters.entry(ev.machine.clone()).or_default();
                    if ev.to != "running" {
                        mt.awake_since = None;
                    }
                    mt.hibernate_asked = false;
                    mt.hib_failures = 0;
                    mt.hib_not_before = None;
                }
                Ok(false) => {}
                Err(e) => eprintln!("tallyd: ledger: {e:#}"),
            }
        }
        while let Ok((id, r)) = hib_rx.try_recv() {
            match r {
                Ok(_) => eprintln!("tallyd: {id} hibernated"),
                Err(e) => {
                    eprintln!("tallyd: hibernate {id}: {e:#}");
                    let _ = ledger.action(&id, "hibernate_refused", &format!("{e:#}"));
                    if let Some(m) = meters.get_mut(&id) {
                        m.hibernate_asked = false;
                        m.hib_failures = m.hib_failures.saturating_add(1);
                        let wait = Duration::from_secs((60u64 << (m.hib_failures - 1).min(4)).min(900));
                        m.hib_not_before = Some(Instant::now() + wait);
                        eprintln!("tallyd: next hibernate try for {id} in {} s", wait.as_secs());
                    }
                }
            }
        }

        // `tally reset --all`: start the books again from this moment.
        if let Ok(req) = fs::read_to_string(RESET_REQ) {
            let reason = serde_json::from_str::<Value>(&req).ok().and_then(|v| v["reason"].as_str().map(str::to_string)).unwrap_or_default();
            for m in meters.values_mut() {
                m.zero_net = m.net_done.plus(m.live_net);
                let mut c = m.cpu_done;
                c += m.live_cpu;
                m.zero_cpu = c;
                m.samples.clear();
            }
            hist.lock().unwrap().clear();
            let usage = format!("{}/usage.jsonl", cfg.state_dir);
            if Path::new(&usage).exists() {
                let _ = fs::rename(&usage, format!("{}/usage-before-reset-{}.jsonl", cfg.state_dir, ledger::now() as u64));
            }
            match ledger.action("*", "reset", &reason) {
                Ok(()) => eprintln!("tallyd: reset: every meter starts from zero now ({reason})"),
                Err(e) => eprintln!("tallyd: reset: ledger: {e:#}"),
            }
            let _ = save_meters(&cfg, &meters);
            let _ = fs::remove_file(RESET_REQ);
        }

        // Machine list every 5 s: names, labels, and a phase check of the ledger.
        if last_list.elapsed() >= Duration::from_secs(5) {
            last_list = Instant::now();
            match vx::list_machines(&cfg) {
                Ok(list) => {
                    machines = list.into_iter().map(|m| (m.id.clone(), m)).collect();
                    for (id, m) in &machines {
                        let known = ledger.last_phase(id).map(str::to_string);
                        if known.as_deref() == Some(m.phase.as_str()) || m.phase.is_empty() {
                            mismatch.remove(id);
                            continue;
                        }
                        // A machine new to the ledger is recorded at once; a phase that
                        // differs must hold for two lists (10 s), so events still being
                        // replayed after a restart are not doubled by an observation.
                        let n = mismatch.entry(id.clone()).or_insert(0);
                        *n += 1;
                        if known.is_none() || *n >= 2 {
                            mismatch.remove(id);
                            if let Err(e) = ledger.observed(id, known.as_deref(), &m.phase) {
                                eprintln!("tallyd: ledger: {e:#}");
                            }
                        }
                    }
                }
                Err(e) => eprintln!("tallyd: {e:#}"),
            }
        }

        // Counters and CPU for every tap.
        let by_tap = machines_by_tap();
        let vmms = vmm_by_tap();
        let (sent, recv) = (open_pinned("TALLY_SENT"), open_pinned("TALLY_RECV"));
        let mut rows_tap: BTreeMap<String, (String, u32, Option<u32>)> = BTreeMap::new();
        for (tap, idx) in taps() {
            let Some(id) = by_tap.get(&tap) else { continue };
            if !Path::new(&pin_path(&tap, idx, "sent")).exists() {
                continue;
            }
            tap_owner.insert(idx, id.clone());
            let m = meters.entry(id.clone()).or_default();
            if m.live_ifindex != Some(idx) {
                if m.live_ifindex.is_some() {
                    // The old tap's final counts arrive through `gone`; until then keep it out.
                    m.live_net = Net::default();
                }
                m.live_ifindex = Some(idx);
                m.live_seed = seeds.get(&idx).map(|s| Net::default().with(s.sent, s.recv)).unwrap_or_default();
                m.live_base = bases.remove(&idx).unwrap_or_default();
                m.awake_since = Some(Instant::now());
                m.samples.clear();
            }
            // Kept every tick, so a meter loaded from an older state file has it too.
            if m.live_tap != tap {
                m.live_tap = tap.clone();
            }
            let t = tx_track.entry(idx).or_insert((Counts::default(), Counts::default()));
            m.live_tx_base = t.0;
            if let Some(tx) = sysfs(&tap, "tx") {
                t.1 = tx;
            }
            let delivered = sub_counts(t.1, t.0);
            if let (Ok(s), Ok(r)) = (&sent, &recv) {
                let (cs, cr) = (sum(s, idx), sum(r, idx));
                m.live_net = m.live_seed.with(cs, cr);
            }
            m.live_net.rb = delivered.bytes;
            m.live_net.rp = delivered.packets;
            let pid = vmms.get(&tap).copied();
            if m.live_pid != pid {
                if m.live_pid.is_some() {
                    m.cpu_done += m.live_cpu;
                }
                m.live_pid = pid;
                m.live_cpu = cpu::Cpu::default();
            }
            if let Some(c) = pid.and_then(cpu::read) {
                // Counters of one VMM never go down. At hibernate the vCPU threads
                // exit just before the process, and a read then sees none of
                // them: keep the highest reading of each.
                m.live_cpu = cpu::Cpu {
                    vmm_us: m.live_cpu.vmm_us.max(c.vmm_us),
                    vcpu_us: m.live_cpu.vcpu_us.max(c.vcpu_us),
                    vcpu_sched_us: m.live_cpu.vcpu_sched_us.max(c.vcpu_sched_us),
                };
            }
            rows_tap.insert(id.clone(), (tap, idx, pid));
        }
        // A VMM that ended without its tap being seen again (hibernate): close it out.
        for (id, m) in meters.iter_mut() {
            if !rows_tap.contains_key(id) {
                if let Some(p) = m.live_pid {
                    if fs::read_to_string(format!("/proc/{p}/comm")).map(|c| c.trim() != "virtax-vmm").unwrap_or(true) {
                        m.cpu_done += m.live_cpu;
                        m.live_cpu = cpu::Cpu::default();
                        m.live_pid = None;
                    }
                }
                m.awake_since = None;
            }
        }

        // Idle detector and rows.
        let now_i = Instant::now();
        let now_t = ledger::now();
        let idle_window = Duration::from_secs(cfg.idle_after_secs);
        let mut rows = Vec::new();
        let ids: BTreeSet<String> = machines.keys().cloned().chain(rows_tap.keys().cloned()).collect();
        for id in ids {
            let m = meters.entry(id.clone()).or_default();
            let net = m.net_done.plus(m.live_net).minus(m.zero_net);
            let mut cpu = m.cpu_done;
            cpu += m.live_cpu;
            let cpu = cpu.minus(m.zero_cpu);
            let info = machines.get(&id);
            let phase = info.map(|i| i.phase.clone()).or_else(|| ledger.last_phase(&id).map(str::to_string)).unwrap_or_default();
            let opted = match (&sel, info) {
                (Some((k, v)), Some(i)) => i.labels.get(k) == Some(v),
                _ => false,
            };
            let mut idle_secs = 0.0;
            if let Some(since) = m.awake_since {
                m.samples.push_back((now_i, net.total_bytes()));
                while m.samples.len() > 2 && now_i.duration_since(m.samples[1].0) >= idle_window {
                    m.samples.pop_front();
                }
                // Idle for as long as the bytes have stayed within the threshold.
                let last = net.total_bytes();
                if let Some(&(t0, _)) = m.samples.iter().find(|(_, b)| last - b <= cfg.idle_threshold_bytes) {
                    idle_secs = now_i.duration_since(t0.max(since)).as_secs_f64();
                }
                let quiet = m.samples.front().is_some_and(|(t, b)| now_i.duration_since(*t) >= idle_window && last - b <= cfg.idle_threshold_bytes);
                if opted && quiet && phase == "running" && !m.hibernate_asked
                    && m.hib_not_before.map_or(true, |t| now_i >= t)
                    && now_i.duration_since(since) >= idle_window
                {
                    m.hibernate_asked = true;
                    let reason = format!("no more than {} bytes in {} s", cfg.idle_threshold_bytes, cfg.idle_after_secs);
                    eprintln!("tallyd: {id} is idle ({reason}): hibernating");
                    let _ = ledger.action(&id, "hibernate", &reason);
                    let (c, tx, id2) = (cfg.clone(), hib_tx.clone(), id.clone());
                    std::thread::spawn(move || {
                        let r = vx::hibernate(&c, &id2);
                        let _ = tx.send((id2, r));
                    });
                }
            }
            let (tap, idx, pid) = rows_tap.get(&id).cloned().map_or((None, None, None), |(t, i, p)| (Some(t), Some(i), p));
            rows.push(json!({
                "machine_id": id, "name": info.map(|i| i.name.clone()), "phase": phase,
                "tap": tap, "ifindex": idx, "vmm_pid": pid,
                "sent_bytes": net.sb, "sent_packets": net.sp, "recv_bytes": net.rb, "recv_packets": net.rp,
                "offered_bytes": net.ob, "offered_packets": net.op,
                "undelivered_bytes": net.ob.saturating_sub(net.rb), "undelivered_packets": net.op.saturating_sub(net.rp),
                "stuck": m.hib_failures > 0,
                "cpu_vmm_us": cpu.vmm_us, "cpu_vcpu_us": cpu.vcpu_us, "cpu_vcpu_sched_us": cpu.vcpu_sched_us,
                "running_secs": (ledger.running_secs(&id, now_t) * 1000.0).round() / 1000.0,
                "idle_secs": (idle_secs * 10.0).round() / 10.0,
                "sleep_opt_in": opted,
                "vcpus": info.map(|i| i.cpus), "memory_bytes": info.map(|i| i.memory),
                "tap_sent_bytes": m.live_net.sb, "tap_recv_bytes": m.live_net.rb, "tap_offered_bytes": m.live_net.ob,
            }));
        }
        let since = ledger.reset_us.map(|r| ledger::rfc3339(r as f64 / 1e6));
        let stats = json!({ "time": now_t, "since": since, "machines": rows });
        let line = stats.to_string();
        println!("{line}");
        {
            let mut h = hist.lock().unwrap();
            h.push_back(line.clone());
            while h.len() > http::HISTORY_SECS {
                h.pop_front();
            }
        }
        if last_sample.elapsed() >= Duration::from_secs(10) {
            last_sample = Instant::now();
            use std::io::Write as _;
            let r = fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(format!("{}/usage.jsonl", cfg.state_dir))
                .and_then(|mut f| writeln!(f, "{}", invoice::sample_line(&stats)));
            if let Err(e) = r {
                eprintln!("tallyd: usage sample: {e}");
            }
        }
        let tmp = format!("{RUN_DIR}/stats.json.tmp");
        fs::write(&tmp, &line)?;
        fs::rename(&tmp, format!("{RUN_DIR}/stats.json"))?;
        if let Err(e) = save_meters(&cfg, &meters) {
            eprintln!("tallyd: save meters: {e:#}");
        }
    }
}

/// `tally invoice [--from T] [--to T] [--machine ID|NAME] [--json]`, from the
/// daemon's live totals (/run/tally/stats.json) and the files it keeps.
fn invoice_cmd() -> Result<()> {
    let cfg = config::Config::load();
    let args: Vec<String> = std::env::args().skip(2).collect();
    let (mut w, mut only, mut as_json) = (invoice::Window { from: None, to: None }, None, false);
    let mut i = 0;
    while i < args.len() {
        let val = || args.get(i + 1).cloned().context("a value is missing");
        match args[i].as_str() {
            "--from" => w.from = Some(invoice::parse_time(&val()?)?),
            "--to" => w.to = Some(invoice::parse_time(&val()?)?),
            "--machine" => only = Some(val()?),
            "--json" => {
                as_json = true;
                i += 1;
                continue;
            }
            a => bail!("unknown argument {a}"),
        }
        i += 2;
    }
    let stats: Value = serde_json::from_str(&fs::read_to_string(format!("{RUN_DIR}/stats.json")).context("no live stats: is tallyd running?")?)?;
    let inv = invoice::build(&cfg, &stats, &w, only.as_deref())?;
    if as_json {
        println!("{inv}");
    } else {
        print!("{}", invoice::render(&inv));
    }
    Ok(())
}

/// `tally reset --all --reason TEXT`: every meter starts from zero now, and time
/// before now is no longer billed. The daemon does it at its next tick and
/// writes a `reset` line, with the reason, to the ledger. Nothing is deleted:
/// the ledger keeps every line, and the old usage samples are kept in a file
/// of their own.
fn reset_cmd() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(2).collect();
    let mut all = false;
    let mut reason = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--all" => all = true,
            "--reason" => {
                reason = Some(args.get(i + 1).cloned().context("--reason needs a text")?);
                i += 1;
            }
            a => bail!("unknown argument {a}"),
        }
        i += 1;
    }
    if !all {
        bail!("tally reset only resets every meter at once: pass --all");
    }
    let reason = reason.filter(|r| !r.trim().is_empty()).context("say why: --reason TEXT (it goes into the ledger)")?;
    let pid = fs::read_to_string(format!("{RUN_DIR}/tallyd.pid")).ok().and_then(|p| p.trim().parse::<u32>().ok());
    if !pid.is_some_and(|p| fs::read_to_string(format!("/proc/{p}/comm")).is_ok_and(|c| c.trim() == "tallyd")) {
        bail!("tallyd is not running; start it first (systemctl start tally)");
    }
    fs::write(RESET_REQ, json!({ "reason": reason }).to_string())?;
    for _ in 0..100 {
        if !Path::new(RESET_REQ).exists() {
            println!("reset done: every meter starts from zero at {} ({reason})", ledger::rfc3339(ledger::now()));
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    bail!("tallyd did not pick up the reset in 10 s; the request is left in {RESET_REQ}")
}

/// When this Linux instance started (PID 1's start), in unix seconds. Under WSL
/// the kernel outlives instance restarts, so the kernel's boot time is not it.
fn instance_start() -> Option<f64> {
    let stat = fs::read_to_string("/proc/1/stat").ok()?;
    let rest = &stat[stat.rfind(')')? + 2..];
    let start_ticks: f64 = rest.split_whitespace().nth(19)?.parse().ok()?;
    let btime: f64 = fs::read_to_string("/proc/stat").ok()?.lines().find_map(|l| l.strip_prefix("btime "))?.trim().parse().ok()?;
    let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) } as f64;
    Some(btime + start_ticks / hz)
}

fn detach() -> Result<()> {
    if let Ok(pid) = fs::read_to_string(format!("{RUN_DIR}/tallyd.pid")) {
        if let Ok(pid) = pid.trim().parse::<i32>() {
            let alive = fs::read_to_string(format!("/proc/{pid}/comm")).map(|c| c.trim() == "tallyd").unwrap_or(false);
            if alive && pid != std::process::id() as i32 {
                unsafe { libc::kill(pid, libc::SIGTERM) };
                for _ in 0..50 {
                    if !Path::new(&format!("/proc/{pid}")).exists() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
                eprintln!("tallyd: stopped tallyd pid {pid}");
            }
        }
    }
    let _ = fs::remove_dir_all(RUN_DIR);
    let mut n = 0;
    if let Ok(dir) = fs::read_dir(PIN_DIR) {
        for e in dir.flatten() {
            fs::remove_file(e.path()).with_context(|| format!("remove {:?}", e.path()))?;
            n += 1;
        }
    }
    if Path::new(PIN_DIR).exists() {
        fs::remove_dir(PIN_DIR).context("remove pin dir")?;
    }
    eprintln!("tallyd: removed {n} pin(s) and {PIN_DIR}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One RTM_DELLINK message: nlmsghdr, ifinfomsg, an IFLA_IFNAME and an IFLA_STATS64.
    fn dellink(idx: u32, tx_packets: u64, tx_bytes: u64) -> Vec<u8> {
        let mut attrs = Vec::new();
        let name = b"virtax-x1\0";
        attrs.extend(((4 + name.len()) as u16).to_ne_bytes());
        attrs.extend(3u16.to_ne_bytes()); // IFLA_IFNAME
        attrs.extend(name);
        while attrs.len() % 4 != 0 {
            attrs.push(0);
        }
        let mut stats = vec![0u64; 24];
        stats[0] = 7; // rx_packets
        stats[1] = tx_packets;
        stats[2] = 999; // rx_bytes
        stats[3] = tx_bytes;
        attrs.extend(((4 + stats.len() * 8) as u16).to_ne_bytes());
        attrs.extend(23u16.to_ne_bytes()); // IFLA_STATS64
        for s in stats {
            attrs.extend(s.to_ne_bytes());
        }
        let len = 16 + 16 + attrs.len();
        let mut m = Vec::new();
        m.extend((len as u32).to_ne_bytes());
        m.extend(17u16.to_ne_bytes()); // RTM_DELLINK
        m.extend([0u8; 10]); // flags, seq, pid
        m.extend([0u8; 4]); // family, pad, type
        m.extend(idx.to_ne_bytes());
        m.extend([0u8; 8]); // flags, change
        m.extend(attrs);
        m
    }

    #[test]
    fn reads_final_tx_counters_from_dellink() {
        let mut b = dellink(83, 12, 7770);
        b.extend(dellink(84, 1, 74));
        let got = dellink_tx(&b);
        assert_eq!(got.len(), 2);
        assert_eq!((got[0].0, got[0].1.packets, got[0].1.bytes), (83, 12, 7770));
        assert_eq!((got[1].0, got[1].1.bytes), (84, 74));
        // a new-link message (16) is ignored
        let mut n = dellink(85, 1, 1);
        n[4] = 16;
        assert!(dellink_tx(&n).is_empty());
    }

    #[test]
    fn reset_zero_point_and_old_state() {
        let total = Net { sb: 10, sp: 1, rb: 5, rp: 1, ob: 8, op: 2 };
        let zero = Net { sb: 4, sp: 1, rb: 5, rp: 0, ob: 9, op: 1 };
        let n = total.minus(zero);
        assert_eq!((n.sb, n.rb, n.ob, n.op), (6, 0, 0, 1));
        // a state file from before milestone 4: received was the offered count
        let old = net_from(&json!([1, 2, 3, 4]));
        assert_eq!((old.rb, old.ob, old.op), (3, 3, 4));
    }
}
