//! The dashboard: one page and three small JSON answers, served by tallyd
//! itself on a plain std TcpListener (no framework, one thread per request).
//!
//!   GET /             the page (dashboard/index.html, built in)
//!   GET /api/live     the last ~2 min of per-second stats lines
//!   GET /api/events   the last ledger lines
//!   GET /api/invoice  the same invoice as `tally invoice` (all time, to now)

use crate::{config::Config, invoice};
use serde_json::Value;
use std::{
    collections::VecDeque,
    fs,
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};

static PAGE: &str = include_str!("../../dashboard/index.html");
pub type History = Arc<Mutex<VecDeque<String>>>;
pub const HISTORY_SECS: usize = 150;

pub fn serve(cfg: Config, hist: History) {
    if cfg.dashboard.is_empty() {
        return;
    }
    let l = match TcpListener::bind(&cfg.dashboard) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("tallyd: dashboard: cannot listen on {}: {e}", cfg.dashboard);
            return;
        }
    };
    eprintln!("tallyd: dashboard on http://{}/", cfg.dashboard);
    thread::spawn(move || {
        for s in l.incoming().flatten() {
            let (cfg, hist) = (cfg.clone(), hist.clone());
            thread::spawn(move || {
                let _ = handle(s, &cfg, &hist);
            });
        }
    });
}

fn handle(mut s: TcpStream, cfg: &Config, hist: &History) -> std::io::Result<()> {
    s.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 2048];
    while !buf.windows(4).any(|w| w == b"\r\n\r\n") && buf.len() < 16384 {
        let n = s.read(&mut chunk)?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let req = String::from_utf8_lossy(&buf);
    let mut first = req.lines().next().unwrap_or("").split_whitespace();
    let (method, path) = (first.next().unwrap_or(""), first.next().unwrap_or("/"));
    let path = path.split('?').next().unwrap_or("/");
    let (code, ctype, body) = match (method, path) {
        ("GET", "/") => (200, "text/html; charset=utf-8", PAGE.to_string()),
        ("GET", "/api/live") => {
            let h = hist.lock().unwrap();
            let lines: Vec<&str> = h.iter().map(|s| s.as_str()).collect();
            (200, "application/json", format!("{{\"history\":[{}]}}", lines.join(",")))
        }
        ("GET", "/api/events") => (200, "application/json", events(cfg)),
        ("GET", "/api/invoice") => {
            let latest = hist.lock().unwrap().back().cloned();
            match latest.and_then(|l| serde_json::from_str::<Value>(&l).ok()) {
                Some(stats) => match invoice::build(cfg, &stats, &invoice::Window { from: None, to: None }, None) {
                    Ok(v) => (200, "application/json", v.to_string()),
                    Err(e) => (500, "application/json", serde_json::json!({ "error": format!("{e:#}") }).to_string()),
                },
                None => (503, "application/json", "{\"error\":\"no stats yet\"}".into()),
            }
        }
        _ => (404, "text/plain", "not found\n".into()),
    };
    let head = format!(
        "HTTP/1.1 {code} {}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        if code == 200 { "OK" } else { "Error" },
        body.len()
    );
    s.write_all(head.as_bytes())?;
    s.write_all(body.as_bytes())
}

/// The last 60 ledger lines, as a JSON array (the ledger holds no secrets).
fn events(cfg: &Config) -> String {
    let text = fs::read_to_string(format!("{}/ledger.jsonl", cfg.state_dir)).unwrap_or_default();
    let lines: Vec<&str> = text.lines().filter(|l| l.starts_with('{')).collect();
    let tail = &lines[lines.len().saturating_sub(60)..];
    format!("{{\"events\":[{}]}}", tail.join(","))
}
