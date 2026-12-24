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
        }
    }
}

pub const PATH: &str = "/etc/tally/tally.toml";

impl Config {
    pub fn load() -> Config {
        let mut c = Config::default();
        let Ok(text) = fs::read_to_string(PATH) else { return c };
        for raw in text.lines() {
            let line = raw.split('#').next().unwrap_or("").trim();
            let Some((k, v)) = line.split_once('=') else { continue };
            let (k, v) = (k.trim(), v.trim().trim_matches('"').to_string());
            match k {
                "idle_after_secs" => c.idle_after_secs = v.parse().unwrap_or(c.idle_after_secs),
                "idle_threshold_bytes" => c.idle_threshold_bytes = v.parse().unwrap_or(c.idle_threshold_bytes),
                "sleep_label" => c.sleep_label = v,
                "vx" => c.vx = v,
                "api" => c.api = v,
                "api_key_file" => c.api_key_file = v,
                "state_dir" => c.state_dir = v,
                _ => eprintln!("tallyd: {PATH}: unknown key {k}"),
            }
        }
        c
    }
}
