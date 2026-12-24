//! tallyd: counts every byte each virtax machine sends and receives.
//!
//! tallyd [run]     attach to every virtax tap, follow netlink for new and
//!                  removed taps, and print one JSON line a second
//! tallyd attach    attach to every tap present now, then exit
//! tallyd once      print one JSON snapshot from the pinned maps, then exit
//! tallyd detach    stop a running tallyd, remove all of Tally's links and pins
//!
//! Tally never touches virtax's own programs, maps or pins: its links are
//! separate TCX links pinned under /sys/fs/bpf/tally.

use anyhow::{bail, Context, Result};
use aya::{
    maps::{Map, MapData, PerCpuHashMap, PerCpuValues},
    programs::{links::FdLink, tc::TcAttachOptions, LinkOrder, SchedClassifier, TcAttachType},
    Ebpf, EbpfLoader,
};
use std::{
    collections::BTreeMap,
    fs,
    path::Path,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const PIN_DIR: &str = "/sys/fs/bpf/tally";
const RUN_DIR: &str = "/run/tally";
const HELD: &str = "/var/lib/virtax/worker/held.json";
const TAP_PREFIX: &str = "virtax-x";
const MAPS: [&str; 2] = ["TALLY_SENT", "TALLY_RECV"];

static BPF_OBJ: &[u8] = aya::include_bytes_aligned!(concat!(env!("OUT_DIR"), "/tally.bpf.o"));

#[repr(C)]
#[derive(Clone, Copy, Default)]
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
            let n = sync_taps(&mut bpf)?;
            eprintln!("tallyd: attached to {n} new tap(s)");
            Ok(())
        }
        "once" => {
            println!("{}", snapshot()?);
            Ok(())
        }
        "detach" => detach(),
        _ => bail!("usage: tallyd [run|attach|once|detach]"),
    }
}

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

/// Attach to taps that have no link yet; drop pins of taps that are gone.
/// Returns how many taps were newly attached.
fn sync_taps(bpf: &mut Ebpf) -> Result<usize> {
    let now = taps();
    // Remove pins (and counts) of taps that no longer exist or changed ifindex.
    if let Ok(dir) = fs::read_dir(PIN_DIR) {
        for e in dir.flatten() {
            let f = e.file_name().to_string_lossy().into_owned();
            let Some(rest) = f.strip_prefix("link-") else { continue };
            let mut parts = rest.rsplitn(3, '-');
            let (_dir, idx, tap) = (parts.next(), parts.next(), parts.next());
            let (Some(idx), Some(tap)) = (idx.and_then(|s| s.parse::<u32>().ok()), tap) else { continue };
            if now.get(tap) != Some(&idx) {
                let _ = fs::remove_file(e.path());
                for m in MAPS {
                    if let Some(map) = bpf.map_mut(m) {
                        if let Ok(mut h) = PerCpuHashMap::<_, u32, Counts>::try_from(map) {
                            let _ = h.remove(&idx);
                        }
                    }
                }
                eprintln!("tallyd: tap {tap} (ifindex {idx}) is gone; removed {f}");
            }
        }
    }
    let mut attached = 0;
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
            attached += 1;
            eprintln!("tallyd: attached to {tap} (ifindex {idx})");
        }
    }
    Ok(attached)
}

/// tap -> machine id, from the worker's own record of what it holds.
fn machines_by_tap() -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let Ok(s) = fs::read_to_string(HELD) else { return out };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&s) else { return out };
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
    let mut c = Counts::default();
    if let Ok(v) = map.get(&idx, 0) {
        for x in v.iter() {
            c.bytes += x.bytes;
            c.packets += x.packets;
        }
    }
    c
}

/// One JSON line: every tap that has a Tally link, with its machine and counts.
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
        rows.push(serde_json::json!({
            "machine_id": machines.get(&tap),
            "tap": tap,
            "ifindex": idx,
            "vmm_pid": vmms.get(&tap),
            "sent_bytes": s.bytes,
            "sent_packets": s.packets,
            "recv_bytes": r.bytes,
            "recv_packets": r.packets,
        }));
    }
    let t = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs_f64();
    Ok(serde_json::json!({ "time": t, "machines": rows }).to_string())
}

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
fn wait_links(fd: i32, ms: i32) -> bool {
    let mut pfd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
    let n = unsafe { libc::poll(&mut pfd, 1, ms) };
    if n <= 0 {
        return false;
    }
    let mut buf = [0u8; 16384];
    while unsafe { libc::recv(fd, buf.as_mut_ptr() as *mut _, buf.len(), 0) } > 0 {}
    true
}

fn run() -> Result<()> {
    fs::create_dir_all(RUN_DIR)?;
    fs::write(format!("{RUN_DIR}/tallyd.pid"), std::process::id().to_string())?;
    let mut bpf = load()?;
    let nl = link_watch()?;
    sync_taps(&mut bpf)?;
    let tick = Duration::from_secs(1);
    let mut next = Instant::now() + tick;
    loop {
        let left = next.saturating_duration_since(Instant::now()).as_millis() as i32;
        if wait_links(nl, left) {
            // Let the worker finish setting the tap up, then attach.
            std::thread::sleep(Duration::from_millis(50));
            if let Err(e) = sync_taps(&mut bpf) {
                eprintln!("tallyd: {e:#}");
            }
            continue;
        }
        next += tick;
        let line = snapshot()?;
        println!("{line}");
        let tmp = format!("{RUN_DIR}/stats.json.tmp");
        fs::write(&tmp, &line)?;
        fs::rename(&tmp, format!("{RUN_DIR}/stats.json"))?;
    }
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
