//! Persistent command history for the console: an in-memory ring (newest last) plus a pending-write
//! queue flushed to `huragok_history.txt` on the worker thread. `record` is cheap and thread-safe
//! (called from `console::submit` on the ImGui thread); disk I/O happens only in `flush` (worker).
//! The `InputText` history callback reads the ring via `len`/`get`.

use std::collections::VecDeque;
use std::io::Write;
use std::sync::Mutex;

const FILE: &str = "huragok_history.txt";

static HIST: Mutex<VecDeque<String>> = Mutex::new(VecDeque::new());
static PENDING: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn path() -> Option<std::path::PathBuf> {
    Some(crate::log::exe_dir()?.join(FILE))
}

/// Load the tail of the history file into the ring (last `config.history` lines). Worker thread.
pub fn init() {
    let cap = crate::config::history_cap();
    if let Some(p) = path() {
        if let Ok(text) = std::fs::read_to_string(&p) {
            if let Ok(mut h) = HIST.lock() {
                for line in text.lines() {
                    let line = line.trim();
                    if !line.is_empty() {
                        h.push_back(line.to_string());
                    }
                }
                while h.len() > cap {
                    h.pop_front();
                }
            }
        }
    }
}

/// Record a submitted command (any thread). Skips a consecutive duplicate; capped to `config.history`.
pub fn record(line: &str) {
    let line = line.trim();
    if line.is_empty() {
        return;
    }
    let cap = crate::config::history_cap().max(1);
    if let Ok(mut h) = HIST.lock() {
        if h.back().map(String::as_str) == Some(line) {
            return; // skip consecutive duplicate
        }
        h.push_back(line.to_string());
        while h.len() > cap {
            h.pop_front();
        }
    }
    if let Ok(mut p) = PENDING.lock() {
        p.push(line.to_string());
    }
}

/// Append any unwritten history lines to disk. Worker thread.
pub fn flush() {
    let batch: Vec<String> = match PENDING.lock() {
        Ok(mut p) if !p.is_empty() => p.drain(..).collect(),
        _ => return,
    };
    let Some(p) = path() else { return };
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&p) {
        for line in &batch {
            let _ = writeln!(f, "{line}");
        }
    }
}

/// Number of history entries.
pub fn len() -> usize {
    HIST.lock().map(|h| h.len()).unwrap_or(0)
}

/// Entry `n` back from the newest (0 = most recent). None if out of range.
pub fn get(n: usize) -> Option<String> {
    let h = HIST.lock().ok()?;
    let len = h.len();
    if n >= len {
        return None;
    }
    h.get(len - 1 - n).cloned()
}
