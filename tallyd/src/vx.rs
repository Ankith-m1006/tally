//! Talking to the cluster through `vx`, the virtax CLI. The API key is read
//! from a root-only file and passed only in the child's environment.

use crate::config::Config;
use anyhow::{bail, Context, Result};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    io::{BufRead, BufReader},
    process::{Command, Stdio},
    sync::mpsc::Sender,
    thread,
    time::Duration,
};

#[derive(Clone, Debug)]
pub struct MachineInfo {
    pub id: String,
    pub name: String,
    pub phase: String,
    pub labels: BTreeMap<String, String>,
    /// From the machine's shape: vCPUs and memory in bytes.
    pub cpus: u64,
    pub memory: u64,
}

fn vx(cfg: &Config) -> Result<Command> {
    let key = std::fs::read_to_string(&cfg.api_key_file).with_context(|| format!("read {}", cfg.api_key_file))?;
    let mut c = Command::new(&cfg.vx);
    c.env("VIRTAX_API", &cfg.api).env("VIRTAX_API_KEY", key.trim()).stdin(Stdio::null());
    Ok(c)
}

/// A list answer is an array, or an object holding one.
fn list_of(v: Value) -> Vec<Value> {
    match v {
        Value::Array(a) => a,
        Value::Object(o) => o.into_iter().find_map(|(_, v)| if let Value::Array(a) = v { Some(a) } else { None }).unwrap_or_default(),
        _ => vec![],
    }
}

pub fn list_machines(cfg: &Config) -> Result<Vec<MachineInfo>> {
    let out = vx(cfg)?.args(["machine", "list", "--json"]).stderr(Stdio::null()).output()?;
    if !out.status.success() {
        bail!("vx machine list failed");
    }
    let v: Value = serde_json::from_slice(&out.stdout)?;
    Ok(list_of(v)
        .into_iter()
        .filter_map(|m| {
            Some(MachineInfo {
                id: m.get("id")?.as_str()?.to_string(),
                name: m.get("name").and_then(|n| n.as_str()).unwrap_or("").to_string(),
                phase: m.get("phase").and_then(|p| p.as_str()).unwrap_or("").to_string(),
                labels: m
                    .get("labels")
                    .and_then(|l| l.as_object())
                    .map(|o| o.iter().map(|(k, v)| (k.clone(), v.as_str().unwrap_or("").to_string())).collect())
                    .unwrap_or_default(),
                cpus: m.pointer("/shape/cpus").and_then(|x| x.as_u64()).unwrap_or(0),
                memory: m.pointer("/shape/memory").and_then(|x| x.as_u64()).unwrap_or(0),
            })
        })
        .collect())
}

/// Ask the cluster to hibernate a machine and wait until it has. Returns how it ended.
pub fn hibernate(cfg: &Config, id: &str) -> Result<String> {
    let out = vx(cfg)?.args(["machine", "hibernate", id, "--wait"]).output()?;
    let text = String::from_utf8_lossy(if out.status.success() { &out.stdout } else { &out.stderr }).trim().to_string();
    if !out.status.success() {
        bail!("{}", text.lines().next().unwrap_or("vx machine hibernate failed"));
    }
    Ok("hibernated".into())
}

/// One phase change of one machine, from the cluster's event stream.
#[derive(Clone, Debug)]
pub struct PhaseEvent {
    pub at: u64,
    pub time: String,
    pub machine: String,
    pub from: String,
    pub to: String,
}

/// Follow `vx cluster events --json` from just after `after` (or from now), forever:
/// the stream is started again if it ends. Phase changes go to `tx`.
pub fn follow_events(cfg: Config, mut after: Option<u64>, tx: Sender<PhaseEvent>) {
    thread::spawn(move || loop {
        let mut cmd = match vx(&cfg) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("tallyd: events: {e:#}");
                thread::sleep(Duration::from_secs(5));
                continue;
            }
        };
        cmd.args(["cluster", "events", "--json"]);
        if let Some(a) = after {
            cmd.args(["--after", &a.to_string()]);
        }
        let mut child = match cmd.stdout(Stdio::piped()).stderr(Stdio::null()).spawn() {
            Ok(c) => c,
            Err(e) => {
                eprintln!("tallyd: events: start vx: {e}");
                thread::sleep(Duration::from_secs(5));
                continue;
            }
        };
        let out = child.stdout.take().unwrap();
        for line in BufReader::new(out).lines().map_while(Result::ok) {
            let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
            let at = v.get("at").and_then(|a| a.as_u64());
            if let Some(a) = at {
                after = Some(after.map_or(a, |b| b.max(a)));
            }
            if v.get("what").and_then(|w| w.as_str()) != Some("machine-phase") {
                continue;
            }
            let s = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
            let ev = PhaseEvent { at: at.unwrap_or(0), time: s("time"), machine: s("machine"), from: s("from"), to: s("to") };
            if tx.send(ev).is_err() {
                return;
            }
        }
        let _ = child.kill();
        let _ = child.wait();
        eprintln!("tallyd: events stream ended; following again after {after:?}");
        thread::sleep(Duration::from_secs(2));
    });
}
