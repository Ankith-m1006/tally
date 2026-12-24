//! The lifecycle ledger: an append-only JSON-lines file of every phase change
//! of every machine, plus what Tally itself did. Billable time is time in the
//! `running` phase only, computed from the ledger alone, so a restart of
//! tallyd rebuilds exactly the same numbers.
//!
//! Line kinds:
//!   {"ts","time","machine_id","from","to","at","source":"cluster"}   from the event stream
//!   {"ts","time","machine_id","from","to","source":"observed"}       a phase tallyd saw that no event explained
//!   {"ts","time","machine_id","action","reason","source":"tally"}    something tallyd did (hibernate,
//!                                                                  hibernate_refused, reset)
//!
//! A `reset` line (machine_id "*") starts the books again: time before it is
//! not billed, and the meters count from zero at that moment. Nothing before
//! it is removed.

use anyhow::Result;
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    fs::{self, OpenOptions},
    io::{BufRead, BufReader, Write},
};

#[derive(Clone, Debug)]
pub struct Change {
    pub ts: f64,
    /// The same instant in whole unix µs, taken from the line's RFC 3339 text
    /// (ns from the cluster, rounded half up), so durations are exact integers.
    pub us: i64,
    pub to: String,
}

pub struct Ledger {
    path: String,
    /// Highest cluster event position written, to resume the stream after it.
    pub last_at: Option<u64>,
    /// Phase changes per machine, in order.
    pub changes: BTreeMap<String, Vec<Change>>,
    /// The latest reset, in unix µs: nothing before it is billed.
    pub reset_us: Option<i64>,
}

impl Ledger {
    pub fn open(dir: &str) -> Result<Ledger> {
        fs::create_dir_all(dir)?;
        let path = format!("{dir}/ledger.jsonl");
        let mut l = Ledger { path, last_at: None, changes: BTreeMap::new(), reset_us: None };
        if let Ok(f) = fs::File::open(&l.path) {
            for line in BufReader::new(f).lines().map_while(Result::ok) {
                if let Ok(v) = serde_json::from_str::<Value>(&line) {
                    l.absorb(&v);
                }
            }
        }
        Ok(l)
    }

    fn absorb(&mut self, v: &Value) {
        if let Some(a) = v.get("at").and_then(|a| a.as_u64()) {
            self.last_at = Some(self.last_at.map_or(a, |b| b.max(a)));
        }
        if v.get("action").and_then(|a| a.as_str()) == Some("reset") {
            if let Some(us) = v.get("time").and_then(|t| t.as_str()).and_then(parse_rfc3339_us) {
                self.reset_us = Some(self.reset_us.map_or(us, |r| r.max(us)));
            }
        }
        let (Some(m), Some(to), Some(ts)) =
            (v.get("machine_id").and_then(|x| x.as_str()), v.get("to").and_then(|x| x.as_str()), v.get("ts").and_then(|x| x.as_f64()))
        else {
            return;
        };
        let list = self.changes.entry(m.to_string()).or_default();
        let us = v.get("time").and_then(|t| t.as_str()).and_then(parse_rfc3339_us).unwrap_or_else(|| to_us_int(ts));
        list.push(Change { ts, us, to: to.to_string() });
        list.sort_by(|a, b| a.ts.total_cmp(&b.ts));
    }

    fn append(&mut self, v: Value) -> Result<()> {
        let mut f = OpenOptions::new().create(true).append(true).open(&self.path)?;
        writeln!(f, "{v}")?;
        f.sync_data()?;
        self.absorb(&v);
        Ok(())
    }

    /// A phase change from the cluster's stream; events already written are skipped.
    pub fn cluster_change(&mut self, at: u64, time: &str, machine: &str, from: &str, to: &str) -> Result<bool> {
        if self.last_at.is_some_and(|l| at <= l) {
            return Ok(false);
        }
        let ts = parse_rfc3339(time).unwrap_or_else(now);
        self.append(json!({"ts": ts, "time": time, "machine_id": machine, "from": from, "to": to, "at": at, "source": "cluster"}))?;
        Ok(true)
    }

    /// The phase tallyd sees now differs from what the ledger says (or the ledger
    /// has never seen this machine): record what was observed, at now.
    pub fn observed(&mut self, machine: &str, from: Option<&str>, to: &str) -> Result<()> {
        let ts = now();
        self.append(json!({"ts": ts, "time": rfc3339(ts), "machine_id": machine, "from": from, "to": to, "source": "observed"}))
    }

    /// The node (this WSL instance) was down from `from_ts` to `to_ts`: the machine
    /// did not run then, though the cluster says it stayed `running`.
    pub fn node_gap(&mut self, machine: &str, from_ts: f64, to_ts: f64) -> Result<()> {
        self.append(json!({"ts": from_ts, "time": rfc3339(from_ts), "machine_id": machine, "from": "running", "to": "down", "source": "node"}))?;
        self.append(json!({"ts": to_ts, "time": rfc3339(to_ts), "machine_id": machine, "from": "down", "to": "running", "source": "node"}))
    }

    pub fn action(&mut self, machine: &str, action: &str, reason: &str) -> Result<()> {
        let ts = now();
        self.append(json!({"ts": ts, "time": rfc3339(ts), "machine_id": machine, "action": action, "reason": reason, "source": "tally"}))
    }

    pub fn last_phase(&self, machine: &str) -> Option<&str> {
        self.changes.get(machine).and_then(|c| c.last()).map(|c| c.to.as_str())
    }

    /// Seconds spent in `running`, up to `at`.
    pub fn running_secs(&self, machine: &str, at: f64) -> f64 {
        let Some(list) = self.changes.get(machine) else { return 0.0 };
        let floor = self.reset_us.map_or(f64::MIN, |r| r as f64 / 1e6);
        let mut total = 0.0;
        for (i, c) in list.iter().enumerate() {
            if c.to != "running" {
                continue;
            }
            let start = c.ts.max(floor);
            let end = list.get(i + 1).map_or(at, |n| n.ts).min(at);
            if end > start {
                total += end - start;
            }
        }
        total
    }

    /// Whole microseconds spent in each phase between `from_us` and `to_us`
    /// (unix µs). Phase change times are taken to the µs, so sums are exact
    /// integers. Time before the machine's first ledger line is not counted.
    pub fn phase_us(&self, machine: &str, from_us: i64, to_us: i64) -> BTreeMap<String, i64> {
        let from_us = from_us.max(self.reset_us.unwrap_or(i64::MIN));
        let mut out = BTreeMap::new();
        let Some(list) = self.changes.get(machine) else { return out };
        for (i, c) in list.iter().enumerate() {
            let start = c.us.max(from_us);
            let end = list.get(i + 1).map_or(to_us, |n| n.us).min(to_us);
            if end > start {
                *out.entry(c.to.clone()).or_insert(0) += end - start;
            }
        }
        out
    }
}

/// Unix seconds (f64) to whole unix microseconds.
pub fn to_us_int(ts: f64) -> i64 {
    (ts * 1e6).round() as i64
}

pub fn now() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

/// "2026-12-24T06:05:20.689983115Z" -> unix seconds. UTC ("Z") only, as the cluster writes it.
pub fn parse_rfc3339(s: &str) -> Option<f64> {
    let s = s.strip_suffix('Z')?;
    let (date, time) = s.split_once('T')?;
    let mut d = date.split('-').map(|x| x.parse::<i64>());
    let (y, mo, da) = (d.next()?.ok()?, d.next()?.ok()?, d.next()?.ok()?);
    let (hms, frac) = time.split_once('.').unwrap_or((time, "0"));
    let mut t = hms.split(':').map(|x| x.parse::<i64>());
    let (h, mi, se) = (t.next()?.ok()?, t.next()?.ok()?, t.next()?.ok()?);
    let frac: f64 = format!("0.{frac}").parse().ok()?;
    Some((days_from_civil(y, mo, da) * 86400 + h * 3600 + mi * 60 + se) as f64 + frac)
}

/// RFC 3339 UTC text to whole unix µs, exactly: integer arithmetic on the digits,
/// the sub-µs part rounded half up.
pub fn parse_rfc3339_us(s: &str) -> Option<i64> {
    let s = s.strip_suffix('Z')?;
    let (date, time) = s.split_once('T')?;
    let mut d = date.split('-').map(|x| x.parse::<i64>());
    let (y, mo, da) = (d.next()?.ok()?, d.next()?.ok()?, d.next()?.ok()?);
    let (hms, frac) = time.split_once('.').unwrap_or((time, ""));
    let mut t = hms.split(':').map(|x| x.parse::<i64>());
    let (h, mi, se) = (t.next()?.ok()?, t.next()?.ok()?, t.next()?.ok()?);
    if frac.len() > 9 || !frac.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let ns: i64 = format!("{frac:0<9}").parse().ok()?;
    Some((days_from_civil(y, mo, da) * 86400 + h * 3600 + mi * 60 + se) * 1_000_000 + (ns + 500) / 1000)
}

pub fn rfc3339(ts: f64) -> String {
    let secs = ts.floor() as i64;
    let (days, rem) = (secs.div_euclid(86400), secs.rem_euclid(86400));
    // civil_from_days
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    let micros = ((ts - ts.floor()) * 1e6).round() as i64;
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{micros:06}Z", rem / 3600, rem % 3600 / 60, rem % 60)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn time_round_trip() {
        let t = parse_rfc3339("2026-12-24T06:05:20.689983115Z").unwrap();
        assert_eq!(rfc3339(t), "2026-12-24T06:05:20.689983Z");
        assert_eq!(parse_rfc3339("1970-01-01T00:00:00Z"), Some(0.0));
        assert_eq!(parse_rfc3339_us("2026-12-24T06:42:52.744123500Z"), Some(1798094572744124));
        assert_eq!(parse_rfc3339_us("2026-12-24T06:42:52.744123499Z"), Some(1798094572744123));
        assert_eq!(parse_rfc3339_us("1970-01-01T00:00:01Z"), Some(1_000_000));
    }
    #[test]
    fn running_only_counts() {
        let mut l = Ledger { path: String::new(), last_at: None, changes: BTreeMap::new(), reset_us: None };
        for (ts, to) in [(100.0, "running"), (160.0, "hibernated"), (200.0, "running"), (230.0, "stopped")] {
            l.changes.entry("m".into()).or_default().push(Change { ts, us: to_us_int(ts), to: to.into() });
        }
        assert_eq!(l.running_secs("m", 1000.0), 90.0);
        assert_eq!(l.running_secs("m", 180.0), 60.0);
        let p = l.phase_us("m", 150_000_000, 1_000_000_000);
        assert_eq!(p["running"], 40_000_000);
        assert_eq!(p["hibernated"], 40_000_000);
        assert_eq!(p["stopped"], 770_000_000);
        // a reset at 210 s: only 210..230 s of running is left
        l.reset_us = Some(210_000_000);
        assert_eq!(l.running_secs("m", 1000.0), 20.0);
        assert_eq!(l.phase_us("m", 0, 1_000_000_000)["running"], 20_000_000);
    }
}
