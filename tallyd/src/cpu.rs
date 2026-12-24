//! CPU time of a VMM process, from /proc.
//!
//! - `vmm_us`: utime+stime of the whole process (/proc/<pid>/stat), which also
//!   includes threads that have already exited: every thread of the VMM,
//!   vhost-net and I/O workers included.
//! - `vcpu_us`: utime+stime of the vCPU threads only (comm `virtax-cpu-N`).
//! - `vcpu_sched_us`: the vCPU threads' scheduler runtime (/proc/.../schedstat),
//!   in nanoseconds rather than clock ticks, as a precise cross-check.

use std::fs;

#[derive(Clone, Copy, Default, Debug)]
pub struct Cpu {
    pub vmm_us: u64,
    pub vcpu_us: u64,
    pub vcpu_sched_us: u64,
}

impl Cpu {
    /// Field by field, never below zero.
    pub fn minus(self, o: Cpu) -> Cpu {
        Cpu {
            vmm_us: self.vmm_us.saturating_sub(o.vmm_us),
            vcpu_us: self.vcpu_us.saturating_sub(o.vcpu_us),
            vcpu_sched_us: self.vcpu_sched_us.saturating_sub(o.vcpu_sched_us),
        }
    }
}

impl std::ops::AddAssign for Cpu {
    fn add_assign(&mut self, o: Cpu) {
        self.vmm_us += o.vmm_us;
        self.vcpu_us += o.vcpu_us;
        self.vcpu_sched_us += o.vcpu_sched_us;
    }
}

fn clk_tck() -> u64 {
    let t = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    if t > 0 { t as u64 } else { 100 }
}

/// utime+stime in clock ticks from a stat line (fields 14 and 15, after the
/// parenthesised comm, which may itself hold spaces).
fn ticks(stat: &str) -> Option<u64> {
    let rest = &stat[stat.rfind(')')? + 2..];
    let f: Vec<&str> = rest.split_whitespace().collect();
    // rest starts at field 3 (state): utime is field 14 -> index 11, stime index 12.
    Some(f.get(11)?.parse::<u64>().ok()? + f.get(12)?.parse::<u64>().ok()?)
}

pub fn read(pid: u32) -> Option<Cpu> {
    let hz = clk_tck();
    let us = |t: u64| t * 1_000_000 / hz;
    let mut c = Cpu { vmm_us: us(ticks(&fs::read_to_string(format!("/proc/{pid}/stat")).ok()?)?), ..Default::default() };
    for t in fs::read_dir(format!("/proc/{pid}/task")).ok()?.flatten() {
        let p = t.path();
        let comm = fs::read_to_string(p.join("comm")).unwrap_or_default();
        if !comm.trim().starts_with("virtax-cpu") {
            continue;
        }
        if let Some(k) = fs::read_to_string(p.join("stat")).ok().as_deref().and_then(ticks) {
            c.vcpu_us += us(k);
        }
        if let Some(ns) = fs::read_to_string(p.join("schedstat")).ok().and_then(|s| s.split_whitespace().next()?.parse::<u64>().ok()) {
            c.vcpu_sched_us += ns / 1000;
        }
    }
    Some(c)
}

#[cfg(test)]
mod tests {
    #[test]
    fn parses_stat_with_spaces_in_comm() {
        let s = "1781 (virtax vmm) S 1 1781 1781 0 -1 4194560 100 0 0 0 250 75 0 0 20 0 21 0 1234 0 0";
        assert_eq!(super::ticks(s), Some(325));
    }
}
