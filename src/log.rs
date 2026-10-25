//! Console + file logging with a clean, Claude-Code-style presentation.
//!
//! Every line is `[tag] message`; the console renders it as a colour-coded bullet
//! plus tag, collapses consecutive duplicates, and mirrors plain text to
//! `huragok_log.txt` next to the game exe. Use the [`rep!`](crate::rep) macro.

use core::ffi::c_void;
use core::sync::atomic::{AtomicPtr, Ordering};
use std::io::Write;
use std::sync::Mutex;

use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
use windows_sys::Win32::Storage::FileSystem::{CreateFileW, WriteFile, OPEN_EXISTING};
use windows_sys::Win32::System::Console::{SetStdHandle, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE};
#[cfg(feature = "console")]
use windows_sys::Win32::System::Console::{
    AllocConsole, GetConsoleMode, SetConsoleMode, SetConsoleOutputCP, SetConsoleTitleW,
    ENABLE_VIRTUAL_TERMINAL_PROCESSING,
};

const RESET: &str = "\x1b[0m";
const ACCENT: &str = "\x1b[38;2;215;119;87m"; // Claude accent (tan/orange)
const DIM: &str = "\x1b[38;2;128;128;128m";
const BOLD: &str = "\x1b[1m";

static CONOUT: AtomicPtr<c_void> = AtomicPtr::new(core::ptr::null_mut());

// Recent plain-text log lines, mirrored for the in-game ImGui console.
static LINES: Mutex<std::collections::VecDeque<String>> =
    Mutex::new(std::collections::VecDeque::new());

struct LogState {
    last: String,
    dup: u32,
    file: Option<std::fs::File>,
}
static STATE: Mutex<LogState> = Mutex::new(LogState {
    last: String::new(),
    dup: 0,
    file: None,
});

/// Subsystem colour palette (prefix match, so `pawnfx` inherits `pawn`). One source of truth for
/// both the debug-console ANSI and the in-game ImGui console (`tag_rgba`).
const TAG_RGB: &[(&str, [u8; 3])] = &[
    ("freecam", [97, 175, 239]),
    ("camhook", [97, 175, 239]),
    ("cam", [97, 175, 239]),
    ("panel", [198, 120, 221]),
    ("imgui", [198, 120, 221]),
    ("demo", [198, 120, 221]),
    ("hud", [198, 120, 221]),
    ("fullbody", [152, 195, 121]),
    ("scale", [152, 195, 121]),
    ("pawn", [229, 192, 123]),
    ("cheat", [229, 192, 123]),
    ("freeze", [229, 192, 123]),
    ("time", [86, 182, 194]),
    ("cine", [86, 182, 194]),
    ("fault", [224, 108, 117]),
    ("err", [224, 108, 117]),
    ("console", [128, 128, 128]),
    ("hook", [128, 128, 128]),
    ("verify", [128, 128, 128]),
    ("scan", [128, 128, 128]),
];
const ACCENT_RGB: [u8; 3] = [215, 119, 87]; // Claude accent (tan/orange)

fn builtin_rgb(tag: &str) -> [u8; 3] {
    for (k, c) in TAG_RGB {
        if tag.starts_with(k) {
            return *c;
        }
    }
    ACCENT_RGB
}

/// ANSI truecolor escape for a tag (debug console; built-in palette only, no lock).
fn tag_color(tag: &str) -> String {
    let [r, g, b] = builtin_rgb(tag);
    format!("\x1b[38;2;{r};{g};{b}m")
}

/// RGB for a tag: a config `[colors]` override first, else the built-in palette (for the ImGui console).
pub fn tag_rgb(tag: &str) -> [u8; 3] {
    crate::config::tag_color_override(tag).unwrap_or_else(|| builtin_rgb(tag))
}

/// Normalized RGBA (alpha 1) for ImGui `TextColored`.
pub fn tag_rgba(tag: &str) -> [f32; 4] {
    let [r, g, b] = tag_rgb(tag);
    [r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0, 1.0]
}

/// The `[tag]` of a stored line, or "" if untagged.
fn tag_of(s: &str) -> &str {
    s.strip_prefix('[')
        .and_then(|r| r.find(']').map(|e| &r[..e]))
        .unwrap_or("")
}

/// Copy the last `max` VISIBLE log lines as `(tag, line)` for the ImGui console. Lines whose tag is
/// hidden (config, prefix match) are skipped unless `huragok diag on`. `tag` drives the colour.
pub fn recent_tagged(out: &mut Vec<(String, String)>, max: usize) {
    out.clear();
    let show = crate::config::show_diag();
    let l = LINES.lock().unwrap_or_else(|e| e.into_inner());
    for s in l.iter() {
        let tag = tag_of(s);
        if !show && !tag.is_empty() && crate::config::is_hidden_tag(tag) {
            continue;
        }
        out.push((tag.to_string(), s.clone()));
    }
    let n = out.len().saturating_sub(max);
    if n > 0 {
        out.drain(..n);
    }
}

fn con_write(s: &str) {
    let h = CONOUT.load(Ordering::Relaxed);
    if h.is_null() {
        return;
    }
    let bytes = s.as_bytes();
    let mut written = 0u32;
    unsafe {
        WriteFile(
            h,
            bytes.as_ptr(),
            bytes.len() as u32,
            &mut written,
            core::ptr::null_mut(),
        );
    }
}

/// Bring logging online. By default there is NO console window: every line goes to
/// `huragok_log.txt` next to the exe and to the in-game ImGui console (both fed by
/// [`emit`]). We still repoint the process std handles at NUL so the game's / Steam's own
/// stdout logging (which can include account identifiers) is discarded rather than surfaced.
///
/// With the `console` feature we additionally open a private console window and keep a
/// handle for colour output, for local debugging.
pub fn init_console() {
    unsafe {
        const GENERIC_WRITE: u32 = 0x4000_0000;
        const FILE_SHARE_RW: u32 = 0x0000_0003;

        // Send any stdout/stderr to NUL. Works whether or not a console exists.
        let nul: Vec<u16> = "NUL".encode_utf16().chain(core::iter::once(0)).collect();
        let devnull = CreateFileW(
            nul.as_ptr(),
            GENERIC_WRITE,
            FILE_SHARE_RW,
            core::ptr::null(),
            OPEN_EXISTING,
            0,
            core::ptr::null_mut(),
        );
        if devnull != INVALID_HANDLE_VALUE {
            SetStdHandle(STD_OUTPUT_HANDLE, devnull);
            SetStdHandle(STD_ERROR_HANDLE, devnull);
        }

        // Preserve the previous session's log one deep before `emit` truncates a fresh one, so a
        // session that produced a great result (e.g. a working possession) is never lost to relaunch.
        if let Some(p) = log_path() {
            let prev = p.with_file_name("huragok_log.prev.txt");
            let _ = std::fs::rename(&p, &prev);
        }

        #[cfg(feature = "console")]
        alloc_debug_console();
    }
}

/// Open a private console window (debug builds only). Keeps a dedicated CONOUT$ handle so
/// our coloured output is independent of the redirected std handles.
#[cfg(feature = "console")]
unsafe fn alloc_debug_console() {
    const GENERIC_WRITE: u32 = 0x4000_0000;
    const GENERIC_READ: u32 = 0x8000_0000;
    const FILE_SHARE_RW: u32 = 0x0000_0003;

    AllocConsole();
    SetConsoleOutputCP(65001); // UTF-8, so glyphs render

    let conout: Vec<u16> = "CONOUT$".encode_utf16().chain(core::iter::once(0)).collect();
    let h = CreateFileW(
        conout.as_ptr(),
        GENERIC_WRITE | GENERIC_READ,
        FILE_SHARE_RW,
        core::ptr::null(),
        OPEN_EXISTING,
        0,
        core::ptr::null_mut(),
    );
    CONOUT.store(h as *mut c_void, Ordering::SeqCst);

    let mut mode = 0u32;
    if GetConsoleMode(h, &mut mode) != 0 {
        SetConsoleMode(h, mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING);
    }
    let title: Vec<u16> = "Huragok - in-game hook engine"
        .encode_utf16()
        .chain(core::iter::once(0))
        .collect();
    SetConsoleTitleW(title.as_ptr());
}

/// Print the startup header.
pub fn banner() {
    let rule = format!("  {DIM}{}{RESET}\n", "\u{2500}".repeat(30));
    con_write(&format!(
        "\n  {BOLD}{ACCENT}\u{25CF}{RESET} {BOLD}Huragok{RESET} {DIM}- in-game hook engine  (v{}, build {}){RESET}\n",
        env!("CARGO_PKG_VERSION"),
        env!("HURAGOK_BUILD")
    ));
    con_write(&rule);
    con_write(&format!(
        "  {DIM}waiting for a mission - hooks automatically once the world loads...{RESET}\n\n"
    ));
    // Also surface a line in the in-game ImGui console (the only log surface by default).
    emit(&format!(
        "[huragok] ready (v{}, build {}) - open the panel with Ctrl+B",
        env!("CARGO_PKG_VERSION"),
        env!("HURAGOK_BUILD")
    ));
}

fn log_path() -> Option<std::path::PathBuf> {
    Some(exe_dir()?.join("huragok_log.txt"))
}

/// The directory the game exe lives in (where we drop huragok_*.txt files).
pub fn exe_dir() -> Option<std::path::PathBuf> {
    Some(std::env::current_exe().ok()?.parent()?.to_path_buf())
}

/// Emit one log line (backs the [`rep!`](crate::rep) macro).
pub fn emit(msg: &str) {
    let mut st = match STATE.lock() {
        Ok(s) => s,
        Err(p) => p.into_inner(),
    };

    // Persistent plain-text log next to the exe.
    if st.file.is_none() {
        if let Some(p) = log_path() {
            st.file = std::fs::File::create(p).ok();
        }
    }
    if let Some(f) = st.file.as_mut() {
        let _ = writeln!(f, "{msg}");
        let _ = f.flush();
    }

    // Mirror into the ring buffer the ImGui console reads (bounded by the config scrollback).
    if let Ok(mut l) = LINES.lock() {
        l.push_back(msg.to_string());
        let cap = crate::config::scrollback().max(1);
        while l.len() > cap {
            l.pop_front();
        }
    }

    // Console: collapse consecutive duplicates.
    if msg == st.last {
        st.dup += 1;
        con_write(&format!("\r    {DIM}repeated x{}{RESET}", st.dup + 1));
        return;
    }
    if st.dup > 0 {
        con_write("\n");
        st.dup = 0;
    }
    st.last.clear();
    st.last.push_str(msg);

    // Indented dump sub-item -> dim continuation, no bullet.
    if msg.starts_with(' ') {
        con_write(&format!("      {DIM}{}{RESET}\n", msg.trim_start()));
        return;
    }
    // "[tag] message" -> ● tag  message
    if let Some(rest) = msg.strip_prefix('[') {
        if let Some(end) = rest.find(']') {
            let tag = &rest[..end];
            let body = rest[end + 1..].trim_start();
            let c = tag_color(tag);
            con_write(&format!("  {c}\u{25CF}{RESET} {c}{tag:<9}{RESET} {body}\n"));
            return;
        }
    }
    con_write(&format!("  {DIM}\u{2022}{RESET} {msg}\n"));
}

/// Log a line, `println!`-style: `rep!("[tag] {}", value)`.
#[macro_export]
macro_rules! rep {
    ($($arg:tt)*) => {
        $crate::log::emit(&::std::format!($($arg)*))
    };
}
