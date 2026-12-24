//! /etc/tally/tally.toml: a flat `key = value` file (TOML subset: numbers and
//! quoted strings, `#` comments). Every key has a default.

use std::fs;

#[derive(Clone, Debug)]
pub struct Config {
    /// A machine with no traffic for this long is idle.
    pub idle_after_secs: u64,
    /// Fewer bytes than this (both directions together) in the idle window
    /// still count as idle: keepalive noise such as ARP.
    pub idle_threshold_bytes: u64,
    /// The label (key=value) that opts a machine in to scale-to-zero.
    pub sleep_label: String,
    pub vx: String,
    pub api: String,
    pub api_key_file: String,
    pub state_dir: String,
    /// Where the dashboard listens (host:port); empty turns it off.
    pub dashboard: String,
    pub prices_file: String,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            idle_after_secs: 60,
            idle_threshold_bytes: 512,
            sleep_label: "tally.sleep=yes".into(),
            vx: "/usr/local/bin/vx".into(),
            api: "172.22.61.39".into(),
            api_key_file: "/etc/tally/api-key".into(),
            state_dir: "/var/lib/tally".into(),
            dashboard: "127.0.0.1:7070".into(),
            prices_file: "/etc/tally/prices.toml".into(),
        }
    }
}

pub const PATH: &str = "/etc/tally/tally.toml";

impl Config {
    pub fn load() -> Config {
        let mut c = Config::default();
        for (k, v) in flat(PATH) {
            let k = k.as_str();
            match k {
                "idle_after_secs" => c.idle_after_secs = v.parse().unwrap_or(c.idle_after_secs),
                "idle_threshold_bytes" => c.idle_threshold_bytes = v.parse().unwrap_or(c.idle_threshold_bytes),
                "sleep_label" => c.sleep_label = v,
                "vx" => c.vx = v,
                "api" => c.api = v,
                "api_key_file" => c.api_key_file = v,
                "state_dir" => c.state_dir = v,
                "dashboard" => c.dashboard = v,
                "prices_file" => c.prices_file = v,
                _ => eprintln!("tallyd: {PATH}: unknown key {k}"),
            }
        }
        c
    }
}

/// The `key = value` pairs of a flat TOML file, in order; none if it cannot be read.
pub fn flat(path: &str) -> Vec<(String, String)> {
    let Ok(text) = fs::read_to_string(path) else { return vec![] };
    text.lines()
        .filter_map(|raw| {
            let line = raw.split('#').next().unwrap_or("").trim();
            let (k, v) = line.split_once('=')?;
            Some((k.trim().to_string(), v.trim().trim_matches('"').to_string()))
        })
        .collect()
}
