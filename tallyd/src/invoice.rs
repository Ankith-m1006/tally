//! `tally invoice`: what each machine used, times a price list.
//!
//! Every quantity is an exact integer that Tally measured: running time in µs
//! from the ledger, CPU in µs (the vCPU threads' schedstat), bytes from the TCX
//! counters (received: what the guest actually took off its tap). Each line's amount is an exact fraction; the machine and grand
//! totals are summed exactly and rounded once, to 1e-6 of the currency. The
//! amounts shown on each line are rounded for display only.
//!
//! Counters for a window come from usage samples (`usage.jsonl`, one every
//! 10 s): a bound in the past uses the last sample at or before it, a bound of
//! "now" uses the live totals. The invoice says when each reading was taken.

use crate::{config, ledger};
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    fs,
    io::{BufRead, BufReader},
};

/// Prices are kept in pico-units of the currency (1e-12), parsed exactly from decimals.
const PICO: i128 = 1_000_000_000_000;
/// One common denominator for every line: lcm(1e6 µs/s, 1e9 B/GB, 2^30·1e6 B·µs/GiB·s).
const D: i128 = (1i128 << 36) * 1_953_125; // 2^36 · 5^9

struct Item {
    key: &'static str,
    what: &'static str,
    unit: &'static str,
    /// Quantity units per priced unit, e.g. 1e6 µs per second.
    per: i128,
}

const ITEMS: [Item; 5] = [
    Item { key: "cpu_second_used", what: "CPU used (vCPU threads)", unit: "CPU-s", per: 1_000_000 },
    Item { key: "vcpu_second_running", what: "vCPUs while running", unit: "vCPU-s", per: 1_000_000 },
    Item { key: "gib_memory_second_running", what: "memory while running", unit: "GiB-s", per: (1i128 << 30) * 1_000_000 },
    Item { key: "gb_sent", what: "sent", unit: "GB", per: 1_000_000_000 },
    Item { key: "gb_received", what: "received", unit: "GB", per: 1_000_000_000 },
];

pub struct Prices {
    pub label: String,
    pub currency: String,
    /// Pico-units per priced unit, by item key; 0 or missing leaves the line out.
    pub pico: BTreeMap<String, i128>,
    pub text: BTreeMap<String, String>,
}

/// "0.000050" -> 50_000_000 pico. Exact; at most 12 decimals.
fn parse_pico(s: &str) -> Option<i128> {
    let (int, frac) = s.split_once('.').unwrap_or((s, ""));
    if frac.len() > 12 || !int.chars().all(|c| c.is_ascii_digit()) || !frac.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let i: i128 = if int.is_empty() { 0 } else { int.parse().ok()? };
    let f: i128 = format!("{frac:0<12}").parse().ok()?;
    Some(i * PICO + f)
}

pub fn load_prices(path: &str) -> Result<Prices> {
    let pairs = config::flat(path);
    if pairs.is_empty() {
        bail!("no prices in {path}");
    }
    let mut p = Prices { label: "demo prices".into(), currency: "DEMO".into(), pico: BTreeMap::new(), text: BTreeMap::new() };
    for (k, v) in pairs {
        match k.as_str() {
            "label" => p.label = v,
            "currency" => p.currency = v,
            _ if ITEMS.iter().any(|i| i.key == k) => {
                let pico = parse_pico(&v).with_context(|| format!("{path}: {k} = {v} is not a decimal number"))?;
                p.pico.insert(k.clone(), pico);
                p.text.insert(k, v);
            }
            _ => eprintln!("tally: {path}: unknown key {k}"),
        }
    }
    Ok(p)
}

/// Cumulative counters of one machine at one reading.
#[derive(Clone, Copy, Default, Debug)]
struct Usage {
    sent: u64,
    recv: u64,
    cpu_us: u64,
    /// Offered to the guest (TCX egress); not billed, shown next to received.
    offered: u64,
}

fn usage_of(row: &Value) -> Usage {
    let g = |k: &str| row.get(k).and_then(|x| x.as_u64()).unwrap_or(0);
    Usage { sent: g("sent_bytes"), recv: g("recv_bytes"), cpu_us: g("cpu_vcpu_sched_us"), offered: g("offered_bytes") }
}

/// Usage samples: (unix µs, machine -> usage), oldest first.
fn load_samples(state_dir: &str) -> Vec<(i64, BTreeMap<String, Usage>)> {
    let mut out = Vec::new();
    let Ok(f) = fs::File::open(format!("{state_dir}/usage.jsonl")) else { return out };
    for line in BufReader::new(f).lines().map_while(Result::ok) {
        let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
        let (Some(ts), Some(m)) = (v["ts"].as_f64(), v["m"].as_object()) else { continue };
        let map = m
            .iter()
            .map(|(id, a)| {
                let g = |i: usize| a.get(i).and_then(|x| x.as_u64()).unwrap_or(0);
                (id.clone(), Usage { sent: g(0), recv: g(1), cpu_us: g(2), offered: if a.as_array().is_some_and(|x| x.len() > 3) { g(3) } else { g(1) } })
            })
            .collect();
        out.push((ledger::to_us_int(ts), map));
    }
    out
}

/// One usage line for usage.jsonl from a stats line.
pub fn sample_line(stats: &Value) -> String {
    let mut m = serde_json::Map::new();
    for r in stats["machines"].as_array().into_iter().flatten() {
        if let Some(id) = r["machine_id"].as_str() {
            let u = usage_of(r);
            m.insert(id.to_string(), json!([u.sent, u.recv, u.cpu_us, u.offered]));
        }
    }
    json!({ "ts": stats["time"], "m": m }).to_string()
}

fn money(num_d_pico: i128) -> String {
    // round half away from zero to 1e-6 of the currency
    let den = D * 1_000_000; // D-units of pico per micro-unit
    let micro = if num_d_pico >= 0 { (num_d_pico + den / 2) / den } else { -((-num_d_pico + den / 2) / den) };
    format!("{}.{:06}", micro / 1_000_000, (micro % 1_000_000).abs())
}

fn exact_decimal(n: u128, per: u128, places: usize) -> String {
    // n / per with `places` decimals, rounded half up (display only)
    let scale = 10u128.pow(places as u32);
    let v = (n * scale + per / 2) / per;
    format!("{}.{:0width$}", v / scale, v % scale, width = places)
}

pub struct Window {
    pub from: Option<f64>,
    pub to: Option<f64>,
}

/// Build the invoice. `stats` is the live stats line (the "now" reading).
pub fn build(cfg: &config::Config, stats: &Value, w: &Window, only: Option<&str>) -> Result<Value> {
    let prices = load_prices(&cfg.prices_file)?;
    let ledger = ledger::Ledger::open(&cfg.state_dir)?;
    let now_us = ledger::to_us_int(stats["time"].as_f64().unwrap_or_else(ledger::now));
    let samples = load_samples(&cfg.state_dir);
    // Nothing before the last `tally reset` is billed.
    let floor = ledger.reset_us.unwrap_or(0);
    let from_us = w.from.map(ledger::to_us_int).unwrap_or(floor).max(floor);
    let to_us = w.to.map(ledger::to_us_int).unwrap_or(now_us).min(now_us);
    if to_us <= from_us {
        bail!("the window is empty: --to must be after --from");
    }
    let live: BTreeMap<String, &Value> =
        stats["machines"].as_array().into_iter().flatten().filter_map(|r| Some((r["machine_id"].as_str()?.to_string(), r))).collect();
    // The reading at a bound: live at now, else the last sample at or before it (none: zero).
    let reading = |id: &str, at_us: i64, is_start: bool| -> (Usage, Option<i64>) {
        if !is_start && at_us >= now_us {
            return (live.get(id).map(|r| usage_of(r)).unwrap_or_default(), Some(now_us));
        }
        if is_start && (w.from.is_none() || ledger.reset_us.is_some_and(|r| at_us <= r)) {
            return (Usage::default(), None);
        }
        match samples.iter().rev().find(|(t, _)| *t <= at_us) {
            Some((t, m)) => (m.get(id).copied().unwrap_or_default(), Some(*t)),
            None => (Usage::default(), None),
        }
    };

    let mut machines = Vec::new();
    let mut grand: i128 = 0;
    for (id, row) in &live {
        if only.is_some_and(|o| o != id && row["name"].as_str() != Some(o)) {
            continue;
        }
        let cpus = row["vcpus"].as_u64().unwrap_or(0) as i128;
        let mem = row["memory_bytes"].as_u64().unwrap_or(0) as i128;
        let phases = ledger.phase_us(id, from_us, to_us);
        let running_us = *phases.get("running").unwrap_or(&0) as i128;
        let (u0, t0) = reading(id, from_us, true);
        let (u1, t1) = reading(id, to_us, false);
        let d = |a: u64, b: u64| b.saturating_sub(a) as i128;
        let qty: BTreeMap<&str, i128> = [
            ("cpu_second_used", d(u0.cpu_us, u1.cpu_us)),
            ("vcpu_second_running", running_us * cpus),
            ("gib_memory_second_running", running_us * mem),
            ("gb_sent", d(u0.sent, u1.sent)),
            ("gb_received", d(u0.recv, u1.recv)),
        ]
        .into_iter()
        .collect();
        let mut lines = Vec::new();
        let mut total: i128 = 0;
        for it in &ITEMS {
            let Some(&p) = prices.pico.get(it.key).filter(|p| **p != 0) else { continue };
            let q = qty[it.key];
            let num = q * p * (D / it.per); // amount, in D-units of pico
            total += num;
            lines.push(json!({
                "item": it.key, "what": it.what, "unit": it.unit,
                "quantity": exact_decimal(q as u128, it.per as u128, 6),
                "price": prices.text[it.key], "amount": money(num),
            }));
        }
        grand += total;
        let iso = |t: Option<i64>| t.map(|t| ledger::rfc3339(t as f64 / 1e6));
        machines.push(json!({
            "machine_id": id, "name": row["name"], "vcpus": cpus as u64, "memory_bytes": mem as u64,
            "running_us": running_us as i64,
            "phase_us": phases,
            "cpu_used_us": qty["cpu_second_used"] as i64,
            "sent_bytes": qty["gb_sent"] as i64, "recv_bytes": qty["gb_received"] as i64,
            "offered_bytes": d(u0.offered, u1.offered) as i64,
            "undelivered_bytes": (d(u0.offered, u1.offered) - qty["gb_received"]).max(0) as i64,
            "counters_read": { "from": iso(t0), "to": iso(t1) },
            "lines": lines, "total": money(total),
        }));
    }
    machines.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()).then(a["machine_id"].as_str().cmp(&b["machine_id"].as_str())));
    Ok(json!({
        "prices": { "label": prices.label, "currency": prices.currency, "per_unit": prices.text },
        "from": if w.from.is_some() || ledger.reset_us.is_some() { Some(ledger::rfc3339(from_us as f64 / 1e6)) } else { None },
        "since_reset": ledger.reset_us.map(|r| ledger::rfc3339(r as f64 / 1e6)),
        "to": ledger::rfc3339(to_us as f64 / 1e6),
        "machines": machines,
        "total": money(grand),
    }))
}

/// The invoice as a plain text table.
pub fn render(inv: &Value) -> String {
    let cur = inv["prices"]["currency"].as_str().unwrap_or("");
    let mut s = String::new();
    s += &format!(
        "Tally invoice  {} to {}\nPrices: {} ({cur})\n",
        inv["from"].as_str().unwrap_or("first record"),
        inv["to"].as_str().unwrap_or(""),
        inv["prices"]["label"].as_str().unwrap_or("")
    );
    for m in inv["machines"].as_array().into_iter().flatten() {
        let us = |k: &str| m[k].as_i64().unwrap_or(0);
        s += &format!(
            "\n{}  {}  ({} vCPU, {} MiB)\n  running {} s   CPU used {} s   sent {} B   received {} B\n",
            m["name"].as_str().unwrap_or("?"),
            m["machine_id"].as_str().unwrap_or(""),
            m["vcpus"],
            m["memory_bytes"].as_u64().unwrap_or(0) >> 20,
            exact_decimal(us("running_us") as u128, 1_000_000, 6),
            exact_decimal(us("cpu_used_us") as u128, 1_000_000, 6),
            us("sent_bytes"),
            us("recv_bytes"),
        );
        if us("undelivered_bytes") > 0 {
            s += &format!(
                "  offered to the guest {} B, of which {} B were not delivered (dropped or still queued; not billed)\n",
                us("offered_bytes"),
                us("undelivered_bytes")
            );
        }
        if let Some(r) = m["counters_read"]["from"].as_str() {
            s += &format!("  counters read at {r} and {}\n", m["counters_read"]["to"].as_str().unwrap_or(""));
        }
        for l in m["lines"].as_array().into_iter().flatten() {
            s += &format!(
                "  {:<26} {:>18} {:<6} x {:>10} = {:>14} {cur}\n",
                l["what"].as_str().unwrap_or(""),
                l["quantity"].as_str().unwrap_or(""),
                l["unit"].as_str().unwrap_or(""),
                l["price"].as_str().unwrap_or(""),
                l["amount"].as_str().unwrap_or("")
            );
        }
        s += &format!("  {:<69} {:>14} {cur}\n", "machine total", m["total"].as_str().unwrap_or(""));
    }
    s += &format!("\nTOTAL {:>78} {cur}\n", inv["total"].as_str().unwrap_or(""));
    s
}

/// "2026-12-24T06:00:00Z", unix seconds, or "-10m" / "-2h" / "-30s" / "-1d" before now.
pub fn parse_time(s: &str) -> Result<f64> {
    if let Some(t) = ledger::parse_rfc3339(s) {
        return Ok(t);
    }
    if let Some(rel) = s.strip_prefix('-') {
        let (n, unit) = rel.split_at(rel.len().saturating_sub(1));
        let mult = match unit {
            "s" => 1.0,
            "m" => 60.0,
            "h" => 3600.0,
            "d" => 86400.0,
            _ => bail!("bad time {s}"),
        };
        return Ok(ledger::now() - n.parse::<f64>().with_context(|| format!("bad time {s}"))? * mult);
    }
    s.parse::<f64>().with_context(|| format!("bad time {s}: use RFC 3339 (…Z), unix seconds, or -10m"))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exact_prices() {
        assert_eq!(parse_pico("0.000050"), Some(50_000_000));
        assert_eq!(parse_pico("2"), Some(2 * PICO));
        assert_eq!(parse_pico("1.5e3"), None);
        // 90 s of CPU at 0.000050 per CPU-s = 0.0045
        assert_eq!(money(90_000_000 * 50_000_000 * (D / 1_000_000)), "0.004500");
        // 1 byte at 0.09 per GB rounds to zero, 1e9 bytes is 0.09
        assert_eq!(money(1_000_000_000 * 90_000_000_000 * (D / 1_000_000_000)), "0.090000");
        assert_eq!(exact_decimal(1_500_000, 1_000_000, 6), "1.500000");
    }
}
