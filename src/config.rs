//! User config: `huragok.ini` next to the game exe. A tiny hand-rolled INI reader (no deps):
//! `[section]` headers, `key = value`, `#`/`;` comments, blank lines ignored; comma-separated lists
//! for tags/colors; surrounding quotes on values are stripped. Loaded on the worker thread, reloaded
//! on file change or via `huragok reload`. Hot values (scrollback, show-diagnostics, history cap) are
//! mirrored into atomics so the log and render hot paths never take the lock.
//!
//! Example `huragok.ini`:
//! ```ini
//! [console]
//! prompt     = "> "
//! scrollback = 500
//! history    = 200
//! width      = 760
//! height     = 440
//!
//! [hidden]                 # tags hidden by default; reveal with `huragok diag on`
//! tags = nat, cl, seed, seedhook, anchor, scan, verify
//!
//! [colors]                 # tag = r,g,b  (extends the built-in palette)
//! possess = 152,195,121
//!
//! [aliases]
//! gg = huragok possess
//! ```

use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::RwLock;
use std::time::UNIX_EPOCH;

const FILE: &str = "huragok.ini";

/// Diagnostic tags hidden by default (prefix match), unless `[hidden] tags = ...` overrides. These
/// are subsystem traces most of which are also cut at the source; hiding the tag is belt-and-braces.
const DEFAULT_HIDDEN: &[&str] = &[
    "scan", "verify", "nat", "cl", "seed", "seedhook", "anchor", "camdiag", "obsteam", "lod", "act",
];

pub struct Config {
    pub prompt: String,
    pub font_scale: f32, // reserved (needs SetWindowFontScale RVA)
    pub opacity: f32,    // reserved (needs SetNextWindowBgAlpha RVA)
    pub width: f32,
    pub height: f32,
    pub hidden_tags: Vec<String>,
    pub colors: Vec<(String, [u8; 3])>,
    pub aliases: Vec<(String, String)>,
}

impl Config {
    const fn empty() -> Self {
        Config {
            prompt: String::new(),
            font_scale: 1.0,
            opacity: 0.0,
            width: 720.0,
            height: 420.0,
            hidden_tags: Vec::new(),
            colors: Vec::new(),
            aliases: Vec::new(),
        }
    }
}

static CONFIG: RwLock<Config> = RwLock::new(Config::empty());
// Hot paths read these instead of taking the lock.
static SCROLLBACK: AtomicUsize = AtomicUsize::new(500);
static HISTORY_CAP: AtomicUsize = AtomicUsize::new(200);
static SHOW_DIAG: AtomicBool = AtomicBool::new(false);
// Reload plumbing (mirrors script.rs).
static RELOAD: AtomicBool = AtomicBool::new(false);
static LAST_MTIME: AtomicU64 = AtomicU64::new(0);
static PRIMED: AtomicBool = AtomicBool::new(false);
static TICK: AtomicUsize = AtomicUsize::new(0);

fn path() -> Option<std::path::PathBuf> {
    Some(crate::log::exe_dir()?.join(FILE))
}

fn mtime_nanos() -> u64 {
    let Some(p) = path() else { return 0 };
    match std::fs::metadata(&p).and_then(|m| m.modified()) {
        Ok(t) => t.duration_since(UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(0),
        Err(_) => 0,
    }
}

/// Load `huragok.ini` (or defaults if absent). Worker thread; call once at startup.
pub fn init() {
    load();
    LAST_MTIME.store(mtime_nanos(), Ordering::Relaxed);
    PRIMED.store(true, Ordering::Relaxed);
}

/// Poll for a file change (throttled ~2 Hz like `script.rs`) or a `huragok reload` request.
pub fn poll() {
    if !PRIMED.load(Ordering::Relaxed) {
        return;
    }
    let forced = RELOAD.swap(false, Ordering::Relaxed);
    if !forced && TICK.fetch_add(1, Ordering::Relaxed) % 30 != 0 {
        return;
    }
    let mt = mtime_nanos();
    if forced || (mt != 0 && mt != LAST_MTIME.load(Ordering::Relaxed)) {
        LAST_MTIME.store(mt, Ordering::Relaxed);
        load();
    }
}

/// Request a reload from the worker (used by the `huragok reload` builtin).
pub fn request_reload() {
    RELOAD.store(true, Ordering::Relaxed);
}

fn strip_quotes(s: &str) -> &str {
    let s = s.trim();
    let b = s.as_bytes();
    if b.len() >= 2
        && ((b[0] == b'"' && b[b.len() - 1] == b'"') || (b[0] == b'\'' && b[b.len() - 1] == b'\''))
    {
        &s[1..s.len() - 1]
    } else {
        s
    }
}

fn parse_rgb(s: &str) -> Option<[u8; 3]> {
    let mut it = s.split(',');
    let r = it.next()?.trim().parse().ok()?;
    let g = it.next()?.trim().parse().ok()?;
    let b = it.next()?.trim().parse().ok()?;
    if it.next().is_some() {
        return None;
    }
    Some([r, g, b])
}

fn load() {
    let mut cfg = Config::empty();
    cfg.hidden_tags = DEFAULT_HIDDEN.iter().map(|s| s.to_string()).collect();
    let mut scrollback = 500usize;
    let mut history = 200usize;
    let mut replaced_hidden = false;
    let mut found = false;

    if let Some(p) = path() {
        if let Ok(text) = std::fs::read_to_string(&p) {
            found = true;
            let mut section = String::new();
            for raw in text.lines() {
                let line = raw.trim();
                if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
                    continue;
                }
                if let Some(s) = line.strip_prefix('[').and_then(|x| x.strip_suffix(']')) {
                    section = s.trim().to_ascii_lowercase();
                    continue;
                }
                let Some((k, v)) = line.split_once('=') else {
                    continue;
                };
                let key = k.trim();
                let val = strip_quotes(v.trim());
                match section.as_str() {
                    "console" => match key {
                        "prompt" => cfg.prompt = val.to_string(),
                        "scrollback" => {
                            if let Ok(n) = val.parse() {
                                scrollback = n;
                            }
                        }
                        "history" => {
                            if let Ok(n) = val.parse() {
                                history = n;
                            }
                        }
                        "font_scale" => {
                            if let Ok(n) = val.parse() {
                                cfg.font_scale = n;
                            }
                        }
                        "opacity" => {
                            if let Ok(n) = val.parse() {
                                cfg.opacity = n;
                            }
                        }
                        "width" => {
                            if let Ok(n) = val.parse() {
                                cfg.width = n;
                            }
                        }
                        "height" => {
                            if let Ok(n) = val.parse() {
                                cfg.height = n;
                            }
                        }
                        _ => crate::rep!("[cfg] unknown [console] key '{key}'"),
                    },
                    "hidden" if key == "tags" => {
                        if !replaced_hidden {
                            cfg.hidden_tags.clear();
                            replaced_hidden = true;
                        }
                        for t in val.split(',') {
                            let t = t.trim();
                            if !t.is_empty() {
                                cfg.hidden_tags.push(t.to_string());
                            }
                        }
                    }
                    "hidden" => crate::rep!("[cfg] unknown [hidden] key '{key}'"),
                    "colors" => match parse_rgb(val) {
                        Some(rgb) => cfg.colors.push((key.to_string(), rgb)),
                        None => crate::rep!("[cfg] bad color '{key} = {val}' (want r,g,b)"),
                    },
                    "aliases" => cfg.aliases.push((key.to_string(), val.to_string())),
                    "" => crate::rep!("[cfg] key '{key}' before any [section] - ignored"),
                    other => crate::rep!("[cfg] unknown section [{other}]"),
                }
            }
        }
    }

    let (na, nc, nh) = (cfg.aliases.len(), cfg.colors.len(), cfg.hidden_tags.len());
    SCROLLBACK.store(scrollback.max(1), Ordering::Relaxed);
    HISTORY_CAP.store(history.max(1), Ordering::Relaxed);
    if let Ok(mut w) = CONFIG.write() {
        *w = cfg;
    }
    if found {
        crate::rep!(
            "[cfg] loaded {FILE}: scrollback={scrollback} history={history} aliases={na} colors={nc} hidden={nh}"
        );
    } else {
        crate::rep!("[cfg] no {FILE} - using defaults (hidden tags: {nh})");
    }
}

// ---- accessors -------------------------------------------------------------------------------

pub fn scrollback() -> usize {
    SCROLLBACK.load(Ordering::Relaxed)
}
pub fn history_cap() -> usize {
    HISTORY_CAP.load(Ordering::Relaxed)
}
pub fn show_diag() -> bool {
    SHOW_DIAG.load(Ordering::Relaxed)
}
pub fn set_show_diag(on: bool) {
    SHOW_DIAG.store(on, Ordering::Relaxed);
}
/// Toggle diagnostics; returns the new state.
pub fn toggle_diag() -> bool {
    let n = !SHOW_DIAG.load(Ordering::Relaxed);
    SHOW_DIAG.store(n, Ordering::Relaxed);
    n
}

/// Is this `[tag]` in the hidden set (prefix match, like the color palette)?
pub fn is_hidden_tag(tag: &str) -> bool {
    CONFIG
        .read()
        .map(|c| c.hidden_tags.iter().any(|t| tag.starts_with(t.as_str())))
        .unwrap_or(false)
}

/// A config `[colors]` override for this tag, if any (prefix match).
pub fn tag_color_override(tag: &str) -> Option<[u8; 3]> {
    CONFIG
        .read()
        .ok()
        .and_then(|c| c.colors.iter().find(|(k, _)| tag.starts_with(k.as_str())).map(|(_, rgb)| *rgb))
}

pub fn prompt() -> String {
    CONFIG.read().map(|c| c.prompt.clone()).unwrap_or_default()
}
pub fn window_size() -> (f32, f32) {
    CONFIG.read().map(|c| (c.width, c.height)).unwrap_or((720.0, 420.0))
}

/// Single-pass first-token alias expansion (no re-expansion, so no cycles). Returns the input
/// unchanged if the first token isn't an alias. Applied at the one routing choke point.
pub fn expand_alias(cmd: &str) -> String {
    let cmd = cmd.trim();
    let (first, rest) = match cmd.split_once(char::is_whitespace) {
        Some((f, r)) => (f, r.trim_start()),
        None => (cmd, ""),
    };
    if let Ok(c) = CONFIG.read() {
        if let Some((_, val)) = c.aliases.iter().find(|(k, _)| k == first) {
            return if rest.is_empty() {
                val.clone()
            } else {
                format!("{val} {rest}")
            };
        }
    }
    cmd.to_string()
}

/// Alias names, for autocomplete candidates.
pub fn alias_names() -> Vec<String> {
    CONFIG
        .read()
        .map(|c| c.aliases.iter().map(|(k, _)| k.clone()).collect())
        .unwrap_or_default()
}
