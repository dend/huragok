//! Native ImGui control panel. The plugin dispatches FImGuiDemo::DrawControls each
//! frame through a .rdata function pointer while the live ImGui context is current.
//! We swap that pointer to our own draw callback, render our panel, then tail-call
//! the original.
//!
//! Every non-trivial widget call is wrapped in `guarded(label, ...)`: a fault is
//! caught (so it can never unbalance the ImGui window stack and hang the game) and
//! logged once with its label, so a wrong RVA/ABI is diagnosable from the log.

use core::ffi::{c_char, c_void};
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;

use crate::cmd::{push, Cmd};
use crate::mem::{base, patch_ptr};
use crate::offsets::*;
use crate::state::cam;

#[repr(C)]
#[derive(Clone, Copy)]
struct ImVec2 {
    x: f32,
    y: f32,
}

type DemoFn = unsafe extern "system" fn(*mut c_void);
type BeginFn = unsafe extern "system" fn(*const c_char, *mut bool, i32) -> bool;
type EndFn = unsafe extern "system" fn();
type TextFn = unsafe extern "system" fn(*const c_char, *const c_char);
type ButtonFn = unsafe extern "system" fn(*const c_char, *const ImVec2) -> bool;
type TreeFn = unsafe extern "system" fn(u32, i32, *const c_char, *const c_char) -> bool;
type ProgressFn = unsafe extern "system" fn(f32, *const ImVec2, *const c_char);
type CheckboxFn = unsafe extern "system" fn(*const c_char, *mut bool) -> bool;
// 0x73191f0 is really ImGui::SliderScalar: (label, data_type, p_data, p_min, p_max, fmt, flags).
// data_type 8 = ImGuiDataType_Float; min/max are pointers to the pointee type (f32 here).
type SliderFn = unsafe extern "system" fn(
    *const c_char,
    i32,
    *mut c_void,
    *const c_void,
    *const c_void,
    *const c_char,
    i32,
) -> bool;
const IMGUI_DATATYPE_FLOAT: i32 = 8;
type InvisibleFn = unsafe extern "system" fn(*const c_char, *const ImVec2, i32) -> bool;
type AddLineFn = unsafe extern "system" fn(*mut u8, *const ImVec2, *const ImVec2, u32, f32);
type AddRectFn = unsafe extern "system" fn(*mut u8, *const ImVec2, *const ImVec2, u32, f32, i32);
type AddCircleFn = unsafe extern "system" fn(*mut u8, *const ImVec2, f32, u32, i32);
// InputText(label, buf, buf_size, flags, callback, user_data) -> bool.
type InputTextFn =
    unsafe extern "system" fn(*const c_char, *mut c_char, usize, i32, *mut c_void, *mut c_void) -> bool;
const IMGUI_INPUT_ENTER_RETURNS_TRUE: i32 = 0x20;
type BeginChildFn = unsafe extern "system" fn(*const c_char, *const ImVec2, i32, i32) -> bool;
type EndChildFn = unsafe extern "system" fn();
type SetScrollHereYFn = unsafe extern "system" fn(f32);
type SetKeyboardFocusHereFn = unsafe extern "system" fn(i32);
// TextColored(&ImVec4, fmt, ...) - varargs; we only ever call it as ("%s", cstr), so the win64 ABI
// puts the colour ptr in RCX, "%s" in RDX and the string in R8 - matched by this 3-arg signature.
type TextColoredFn = unsafe extern "system" fn(*const ImVec4, *const c_char, *const c_char);
type SameLineFn = unsafe extern "system" fn(f32, f32); // SameLine(offset_from_start_x, spacing_w)
type PushStyleColorFn = unsafe extern "system" fn(i32, *const ImVec4); // (ImGuiCol, &ImVec4)
type PopStyleColorFn = unsafe extern "system" fn(i32); // PopStyleColor(count)
// ImGuiCol indices (Dear ImGui 1.90) used for colouring buttons.
const IMGUI_COL_TEXT: i32 = 0;
const IMGUI_COL_BUTTON: i32 = 21;
const IMGUI_COL_BUTTON_HOVERED: i32 = 22;
const IMGUI_COL_BUTTON_ACTIVE: i32 = 23;

#[repr(C)]
#[derive(Clone, Copy)]
struct ImVec4 {
    x: f32,
    y: f32,
    z: f32,
    w: f32,
}

// InputText callback flags (added to the input flags to opt into the callback events).
const IMGUI_INPUT_CALLBACK_COMPLETION: i32 = 0x40; // Tab
const IMGUI_INPUT_CALLBACK_HISTORY: i32 = 0x80; // Up/Down
// Callback event keys (ImGuiKey values passed in EventKey during a history callback).
const IMGUI_KEY_UP: i32 = 0x203;
const IMGUI_KEY_DOWN: i32 = 0x204;

/// Dear ImGui 1.90 `ImGuiInputTextCallbackData` (0x40 bytes). Field offsets verified by disassembly;
/// the `#[repr(C)]` layout below reproduces them exactly (Ctx +0, EventFlag +8, ... SelectionEnd +0x3C).
#[repr(C)]
struct InputTextCallbackData {
    ctx: *mut c_void,       // +0x00
    event_flag: i32,        // +0x08 - which callback fired
    flags: i32,             // +0x0C
    user_data: *mut c_void, // +0x10
    event_char: u16,        // +0x18
    event_key: i32,         // +0x1C
    buf: *mut c_char,       // +0x20 - editable buffer (points at ConsoleState.buf)
    buf_text_len: i32,      // +0x28
    buf_size: i32,          // +0x2C
    buf_dirty: bool,        // +0x30
    cursor_pos: i32,        // +0x34
    selection_start: i32,   // +0x38
    selection_end: i32,     // +0x3C
}
type InputTextCallback = unsafe extern "system" fn(*mut InputTextCallbackData) -> i32;

static ORIG_DEMO: AtomicUsize = AtomicUsize::new(0);
static HOOKED: AtomicBool = AtomicBool::new(false);
static PANEL: AtomicBool = AtomicBool::new(false);
static SHOW_DIRECTOR: AtomicBool = AtomicBool::new(false); // machinima Director window open
static SHOW_CONSOLE: AtomicBool = AtomicBool::new(false); // ImGui console window open
static INVULN: AtomicBool = AtomicBool::new(false); // invulnerability checkbox state
// On/off toggles whose state we track ourselves (the game does not report it back).
static HIDE_BODY: AtomicBool = AtomicBool::new(false);
static CAMO_FX: AtomicBool = AtomicBool::new(false);
static OVERSHIELD: AtomicBool = AtomicBool::new(false);
static CINEMATIC: AtomicBool = AtomicBool::new(false);
static SIM_FROZEN: AtomicBool = AtomicBool::new(false);
static FAULTED_WIDGETS: Mutex<Vec<&'static str>> = Mutex::new(Vec::new());

const CONSOLE_BUF_CAP: usize = 256;
const CONSOLE_FILTER_CAP: usize = 128;

/// All console-window state, owned by the ImGui draw thread (single instance in `CONSOLE`). The
/// input buffer is edited in place by ImGui; the rest drives history recall, Tab-completion, the
/// substring filter, first-open sizing and focus.
struct ConsoleState {
    buf: [u8; CONSOLE_BUF_CAP],    // the live command line (ImGui edits this in place)
    filter: [u8; CONSOLE_FILTER_CAP], // substring filter for the log
    hist_pos: Option<usize>,       // None = editing live; Some(n) = n entries back from newest
    stash: [u8; CONSOLE_BUF_CAP],  // the live line, saved while browsing history
    stash_len: usize,
    reclaim_focus: bool, // grab keyboard focus into the input on the next frame
    sized: bool,         // first-open window size has been applied
}

// Only touched on the ImGui draw thread; the history callback runs there too (inside InputText).
static mut CONSOLE: ConsoleState = ConsoleState {
    buf: [0u8; CONSOLE_BUF_CAP],
    filter: [0u8; CONSOLE_FILTER_CAP],
    hist_pos: None,
    stash: [0u8; CONSOLE_BUF_CAP],
    stash_len: 0,
    reclaim_focus: false,
    sized: false,
};
// Latched off if TextColored ever faults, so the console falls back to plain Text without re-probing.
static COLORED_OK: AtomicBool = AtomicBool::new(true);

/// Read a NUL-terminated buffer (up to `cap` bytes) into an owned String (lossy). Panic-free.
unsafe fn read_cstr(p: *const u8, cap: usize) -> String {
    let mut n = 0usize;
    while n < cap && *p.add(n) != 0 {
        n += 1;
    }
    String::from_utf8_lossy(core::slice::from_raw_parts(p, n)).into_owned()
}

/// Replace the InputText buffer with `text` (ImGui's honored write-back recipe). Panic-free: clamps
/// to the real buffer size, NUL-terminates, and updates the length/cursor/dirty fields ImGui reads.
unsafe fn cb_set_text(data: *mut InputTextCallbackData, text: &[u8]) {
    let buf = (*data).buf as *mut u8;
    let cap = (*data).buf_size.max(0) as usize;
    if buf.is_null() || cap == 0 {
        return;
    }
    let n = text.len().min(cap - 1);
    core::ptr::copy_nonoverlapping(text.as_ptr(), buf, n);
    *buf.add(n) = 0;
    (*data).buf_text_len = n as i32;
    (*data).cursor_pos = n as i32;
    (*data).buf_dirty = true;
}

/// Longest common byte prefix of the candidates, trimmed to a valid UTF-8 boundary (candidates are
/// ASCII, so this only matters defensively).
fn common_prefix(items: &[String]) -> String {
    let Some(first) = items.first() else {
        return String::new();
    };
    let first = first.as_bytes();
    let mut end = first.len();
    for it in &items[1..] {
        let b = it.as_bytes();
        let mut i = 0;
        while i < end && i < b.len() && b[i] == first[i] {
            i += 1;
        }
        end = i;
    }
    while end > 0 && core::str::from_utf8(&first[..end]).is_err() {
        end -= 1;
    }
    String::from_utf8_lossy(&first[..end]).into_owned()
}

/// Tab-completion: extend the line to the common prefix of the candidates, or cycle through them if
/// it can't be extended further. Allocation here is fine - it only runs on a Tab keypress.
unsafe fn cb_complete(data: *mut InputTextCallbackData) {
    let buf = (*data).buf as *const u8;
    if buf.is_null() {
        return;
    }
    let n = ((*data).buf_text_len.max(0) as usize).min(CONSOLE_BUF_CAP - 1);
    let line = read_cstr(buf, n);
    let cands = crate::command::candidates(line.trim_start());
    if cands.is_empty() {
        return;
    }
    let lcp = common_prefix(&cands);
    if lcp.len() > line.len() {
        if cands.len() == 1 {
            let mut t = cands[0].clone();
            t.push(' ');
            cb_set_text(data, t.as_bytes());
        } else {
            cb_set_text(data, lcp.as_bytes());
        }
    } else {
        // Can't extend - cycle to the next candidate after the one currently shown.
        let idx = cands
            .iter()
            .position(|c| c.as_str() == line)
            .map(|i| (i + 1) % cands.len())
            .unwrap_or(0);
        let mut t = cands[idx].clone();
        if cands.len() == 1 {
            t.push(' ');
        }
        cb_set_text(data, t.as_bytes());
    }
}

/// Up/Down history recall. On the first Up we stash the live line so Down can restore it.
unsafe fn cb_history(data: *mut InputTextCallbackData, st: &mut ConsoleState) {
    let len = crate::history::len();
    if len == 0 {
        return;
    }
    match (*data).event_key {
        IMGUI_KEY_UP => {
            let next = match st.hist_pos {
                None => {
                    // Save the current live line before we start browsing.
                    let cur = ((*data).buf_text_len.max(0) as usize).min(st.stash.len() - 1);
                    let src = (*data).buf as *const u8;
                    if !src.is_null() {
                        core::ptr::copy_nonoverlapping(src, st.stash.as_mut_ptr(), cur);
                    }
                    st.stash_len = cur;
                    0
                }
                Some(p) => (p + 1).min(len - 1),
            };
            st.hist_pos = Some(next);
            if let Some(s) = crate::history::get(next) {
                cb_set_text(data, s.as_bytes());
            }
        }
        IMGUI_KEY_DOWN => match st.hist_pos {
            None => {}
            Some(0) => {
                st.hist_pos = None;
                let n = st.stash_len.min(st.stash.len());
                let stash = st.stash; // copy out (Copy) so the write into buf doesn't alias
                cb_set_text(data, &stash[..n]);
            }
            Some(p) => {
                let np = p - 1;
                st.hist_pos = Some(np);
                if let Some(s) = crate::history::get(np) {
                    cb_set_text(data, s.as_bytes());
                }
            }
        },
        _ => {}
    }
}

/// InputText callback (runs on the ImGui draw thread, inside InputText). MUST stay panic-free
/// (`panic = abort`): only checked ops, no unwrap. A hardware fault here is caught by the `guarded`
/// SEH frame around the InputText call.
unsafe extern "system" fn console_cb(data: *mut InputTextCallbackData) -> i32 {
    if data.is_null() {
        return 0;
    }
    let st = &mut *core::ptr::addr_of_mut!(CONSOLE);
    match (*data).event_flag {
        IMGUI_INPUT_CALLBACK_COMPLETION => cb_complete(data),
        IMGUI_INPUT_CALLBACK_HISTORY => cb_history(data, st),
        _ => {}
    }
    0
}

// Skulls shown as checkboxes: (label with explainer, hs skull name). Toggling one runs
// `hs:skull_enable <name> true|false`. State is what the user last set (the game does not
// report skull state back cheaply).
// Every gameplay skull, generated from the simulation module (name, hs name).
const SKULLS: &[(&str, &str)] = &[
    ("Third Person", "skull_third_person"),
    ("Night Vision", "skull_night_vision"),
    ("Bandanna", "skull_bandanna"),
    ("Adaptation", "skull_adaptation"),
    ("Angry", "skull_angry"),
    ("Armistice", "skull_armistice"),
    ("Assassin", "skull_assassin"),
    ("Birthday Party", "skull_birthday_party"),
    ("Black Eye", "skull_black_eye"),
    ("Blind", "skull_blind"),
    ("Bonded Pair", "skull_bonded_pair"),
    ("Boom", "skull_boom"),
    ("Boots Off The Ground", "skull_boots_off_the_ground"),
    ("Catch", "skull_catch"),
    ("Efficient", "skull_efficient"),
    ("Eye Patch", "skull_eye_patch"),
    ("Famine", "skull_famine"),
    ("Floor Is Lava", "skull_floor_is_lava"),
    ("Fog", "skull_fog"),
    ("Foreign", "skull_foreign"),
    ("Fragile", "skull_fragile"),
    ("Ghost", "skull_ghost"),
    ("Give And Take", "skull_give_and_take"),
    ("Grunt Birthday Party", "skull_grunt_birthday_party"),
    ("Grunt Funeral", "skull_grunt_funeral"),
    ("Hip Fire", "skull_hip_fire"),
    ("Iron", "skull_iron"),
    ("IWHBYD", "skull_iwhbyd"),
    ("Jacked", "skull_jacked"),
    ("Johnny Ammo Tree", "skull_johnny_ammo_tree"),
    ("Leadhead", "skull_leadhead"),
    ("Lights Out", "skull_lights_out"),
    ("Magnified", "skull_magnified"),
    ("Malfunction", "skull_malfunction"),
    ("Masterblaster", "skull_masterblaster"),
    ("Mythic", "skull_mythic"),
    ("Pinata", "skull_pinata"),
    ("Pop", "skull_pop"),
    ("Recession", "skull_recession"),
    ("Reload", "skull_reload"),
    ("Riskrun", "skull_riskrun"),
    ("Scarab", "skull_scarab"),
    ("So Angry", "skull_so_angry"),
    ("Spore Visibility", "skull_spore_visibility"),
    ("Stow And Grow", "skull_stow_and_grow"),
    ("Superman", "skull_superman"),
    ("Swarm", "skull_swarm"),
    ("Temperamental", "skull_temperamental"),
    ("That's Just Wrong", "skull_thats_just_wrong"),
    ("They Come Back", "skull_they_come_back"),
    ("Thunderstorm", "skull_thunderstorm"),
    ("Tilt", "skull_tilt"),
    ("Tough Luck", "skull_tough_luck"),
];
static SKULL_STATE: [AtomicBool; SKULLS.len()] = [const { AtomicBool::new(false) }; SKULLS.len()];

/// Run a widget call under SEH. On fault, skip it and log the label once.
fn guarded(label: &'static str, f: impl FnMut()) {
    if crate::seh::guard(f) {
        return;
    }
    if let Ok(mut v) = FAULTED_WIDGETS.lock() {
        if !v.contains(&label) {
            v.push(label);
            crate::rep!("[panel] widget '{label}' faulted (guarded); skipping it");
        }
    }
}

/// Swap the DrawControls dispatch pointer to our draw callback.
pub fn install() {
    if HOOKED.load(Ordering::Relaxed) {
        return;
    }
    unsafe {
        let slot = (base() + DRAWCONTROLS_SLOT) as *mut usize;
        let expect = base() + DRAWCONTROLS;
        let cur = *slot;
        crate::rep!("[demo] fnptr@{:p} = {:#x} (expect {:#x})", slot, cur, expect);
        if cur != expect {
            crate::rep!("[demo] MISMATCH - RVA off, not swapping");
            HOOKED.store(true, Ordering::Relaxed);
            return;
        }
        ORIG_DEMO.store(cur, Ordering::Relaxed);
        let detour: DemoFn = demo_hook;
        patch_ptr(slot, detour as usize);
        HOOKED.store(true, Ordering::Relaxed);
        crate::rep!("[demo] DrawControls hook installed. B toggles the panel.");
    }
}

/// Toggle the panel (installs the hook on first use).
pub fn toggle() {
    if !HOOKED.load(Ordering::Relaxed) {
        install();
    }
    let on = !PANEL.load(Ordering::Relaxed);
    PANEL.store(on, Ordering::Relaxed);
    crate::rep!("[panel] {}", if on { "ON" } else { "OFF" });
}

unsafe extern "system" fn demo_hook(self_: *mut c_void) {
    crate::perf::tick(); // read GAverageFPS each frame (plain global read, thread-safe)
    // Clean-capture mode: while a path plays with "Hide UI" on, draw nothing of ours.
    let hide = crate::paths::hide_ui_during_playback();
    if PANEL.load(Ordering::Relaxed) && !hide {
        // Backstop guard around the whole draw, on top of the per-widget guards.
        guarded("panel", || unsafe { draw_panel() });
    }
    let orig: DemoFn = core::mem::transmute(ORIG_DEMO.load(Ordering::Relaxed));
    orig(self_);
}

#[allow(unused_assignments)]
unsafe fn draw_panel() {
    let begin: BeginFn = core::mem::transmute(base() + IMGUI_BEGIN);
    let end: EndFn = core::mem::transmute(base() + IMGUI_END);
    let text: TextFn = core::mem::transmute(base() + IMGUI_TEXT);
    let button: ButtonFn = core::mem::transmute(base() + IMGUI_BUTTON);
    let tree: TreeFn = core::mem::transmute(base() + IMGUI_TREENODE);
    let progress: ProgressFn = core::mem::transmute(base() + IMGUI_PROGRESS_BAR);
    let checkbox: CheckboxFn = core::mem::transmute(base() + IMGUI_CHECKBOX);
    let slider: SliderFn = core::mem::transmute(base() + IMGUI_SLIDER_FLOAT);

    static FULL: ImVec2 = ImVec2 { x: -1.0, y: 0.0 };
    const OPEN: i32 = 0x20;
    let mut hid: u32 = 0xC0DE_0001;

    macro_rules! header {
        ($label:expr, $extra:expr) => {{
            let id = hid;
            hid = hid.wrapping_add(1);
            tree(id, 0x1A | $extra, $label.as_ptr() as *const c_char, core::ptr::null())
        }};
    }
    macro_rules! btn {
        ($label:expr) => {
            button($label.as_ptr() as *const c_char, &FULL)
        };
    }
    macro_rules! label {
        ($s:expr) => {
            text(b"%s\0".as_ptr() as *const c_char, $s.as_ptr() as *const c_char)
        };
    }
    macro_rules! line {
        ($($arg:tt)*) => {
            if let Ok(t) = std::ffi::CString::new(format!($($arg)*)) {
                text(b"%s\0".as_ptr() as *const c_char, t.as_ptr());
            }
        };
    }
    // A checkbox backed by a tracked AtomicBool that pushes $on when checked, $off when
    // cleared. For features that are conceptually on/off but drive two separate commands.
    macro_rules! toggle {
        ($label:expr, $state:expr, $on:expr, $off:expr) => {{
            let mut v = $state.load(Ordering::Relaxed);
            let mut ch = false;
            guarded("toggle", || {
                ch = checkbox($label.as_ptr() as *const c_char, &mut v)
            });
            if ch {
                $state.store(v, Ordering::Relaxed);
                push(if v { $on } else { $off });
            }
        }};
    }

    if !begin(b"Huragok\0".as_ptr() as *const c_char, core::ptr::null_mut(), 0) {
        end();
        return;
    }

    // ---- Stats ----
    if header!(b"Stats\0", OPEN) {
        let (h, s, alive, total, valid) = crate::stats::snapshot();
        if valid {
            let hp = std::ffi::CString::new(format!("Health {h:.0}%")).unwrap_or_default();
            let hf = if h.is_finite() { (h / 100.0).clamp(0.0, 1.0) } else { 0.0 };
            guarded("health bar", || progress(hf, &FULL, hp.as_ptr()));
            let sp = std::ffi::CString::new(format!("Shield {s:.0}%")).unwrap_or_default();
            let sf = if s.is_finite() { (s / 100.0).clamp(0.0, 1.0) } else { 0.0 };
            guarded("shield bar", || progress(sf, &FULL, sp.as_ptr()));
            if total < 0 {
                label!(b"Enemies  counting...\0");
            } else {
                line!("Enemies  {alive} alive / {total} total");
            }
        } else {
            label!(b"waiting for pawn...\0");
        }
        line!("FPS  {:.0}", crate::perf::current());
        guarded("fps graph", || unsafe { draw_fps_graph() });
    }

    // ---- Campaign / Mission ----
    if header!(b"Campaign\0", OPEN) {
        let (level, diff, cp, seg) = crate::campaign::snapshot();
        if level.is_empty() {
            label!(b"mission: (loading)\0");
        } else {
            line!("Mission: {}", level);
        }
        if !diff.is_empty() {
            line!("Difficulty: {}", diff);
        }
        if cp >= 0 {
            line!("Checkpoint: {}", cp);
        }
        if seg >= 0 {
            line!("Segment: {}", seg);
        }
        if btn!(b"Diag: mission\0") {
            push(Cmd::DiagMission);
        }
    }

    // ---- Play as AI (possession) ----
    if header!(b"Play as AI\0", OPEN) {
        match crate::possess::possessed_team_name() {
            Some(team) => {
                // Faction is automatic (player observer team = the possessed sect, restored on
                // release); possession/control is all via Ctrl+G, so there's nothing to toggle here.
                let t = std::ffi::CString::new(format!(
                    "Possessing a {team} unit. Ctrl+G to release."
                ))
                .unwrap_or_default();
                text(b"%s\0".as_ptr() as *const c_char, t.as_ptr());
            }
            None => {
                let t = std::ffi::CString::new("Ctrl+G to possess the enemy you're aiming at.")
                    .unwrap_or_default();
                text(b"%s\0".as_ptr() as *const c_char, t.as_ptr());
            }
        }
    }

    // ---- Machinima ----
    if header!(b"Machinima\0", OPEN) {
        let mut fc = cam().freecam;
        let mut ch = false;
        guarded("free-cam checkbox", || {
            ch = checkbox(b"Free-cam\0".as_ptr() as *const c_char, &mut fc)
        });
        if ch {
            let mut c = cam();
            c.freecam = fc;
            if fc {
                c.seed = true;
            }
            drop(c);
            push(if fc { Cmd::Freeze } else { Cmd::Unfreeze });
        }
        let mut mo = cam().mouse;
        let mut ch = false;
        guarded("mouse checkbox", || {
            ch = checkbox(b"Mouse-look\0".as_ptr() as *const c_char, &mut mo)
        });
        if ch {
            cam().mouse = mo;
        }
        let mut fov = cam().fov;
        let (fmin, fmax) = (20.0f32, 140.0f32);
        let mut ch = false;
        guarded("fov slider", || {
            ch = slider(
                b"FOV\0".as_ptr() as *const c_char,
                IMGUI_DATATYPE_FLOAT,
                &mut fov as *mut f32 as *mut c_void,
                &fmin as *const f32 as *const c_void,
                &fmax as *const f32 as *const c_void,
                b"%.0f\0".as_ptr() as *const c_char,
                0,
            )
        });
        if ch {
            let mut c = cam();
            c.fov = fov;
            c.fov_locked = true;
        }
        let mut td = crate::pawn::time_dilation();
        let (tmin, tmax) = (0.05f32, 4.0f32);
        let mut ch = false;
        guarded("time slider", || {
            ch = slider(
                b"Time\0".as_ptr() as *const c_char,
                IMGUI_DATATYPE_FLOAT,
                &mut td as *mut f32 as *mut c_void,
                &tmin as *const f32 as *const c_void,
                &tmax as *const f32 as *const c_void,
                b"%.2f\0".as_ptr() as *const c_char,
                0,
            )
        });
        if ch {
            push(Cmd::Slomo(td));
        }
        if btn!(b"Time reset (1x)\0") {
            push(Cmd::Slomo(1.0));
        }
        if btn!(b"FOV reset\0") {
            let mut c = cam();
            c.fov = 90.0;
            c.fov_locked = false;
        }
        toggle!(b"Cinematic (hide HUD/player)\0", CINEMATIC, Cmd::CineOn, Cmd::CineOff);
        toggle!(b"Freeze sim (Blam)\0", SIM_FROZEN, Cmd::SimFreeze, Cmd::SimUnfreeze);
        if btn!(b"Pause toggle\0") {
            push(Cmd::Pause);
        }
        if btn!(b"Diag: time timer\0") {
            push(Cmd::DiagTime);
        }
    }

    // ---- Timeline / Director ----
    if header!(b"Timeline\0", OPEN) {
        let snap = crate::paths::snapshot();
        line!(
            "{} keyframes   {}",
            snap.kfs.len(),
            if snap.playing { "playing" } else { "stopped" }
        );
        if btn!(b"Add Keyframe\0") {
            crate::paths::add();
        }
        let dir_open = SHOW_DIRECTOR.load(Ordering::Relaxed);
        let dir_clicked = if dir_open { btn!(b"Close Director\0") } else { btn!(b"Open Director\0") };
        if dir_clicked {
            SHOW_DIRECTOR.store(!dir_open, Ordering::Relaxed);
        }
    }

    // ---- Character / Pawn ----
    if header!(b"Character / Pawn\0", 0) {
        toggle!(b"Hide body\0", HIDE_BODY, Cmd::PawnHide, Cmd::PawnShow);
        // Flashlight off is unsolved (the visible beam is a volumetric cone, not the light
        // component). Tracked in issue #1; control removed until it works.
    }

    // ---- Pawn FX ----
    if header!(b"Pawn FX\0", 0) {
        toggle!(b"Active camo\0", CAMO_FX, Cmd::CamoOn, Cmd::CamoOff);
        toggle!(b"Overshield\0", OVERSHIELD, Cmd::OvershieldOn, Cmd::OvershieldOff);
        if btn!(b"Shield-break FX\0") {
            push(Cmd::ShieldBreak);
        }
        if btn!(b"Recharge FX\0") {
            push(Cmd::RechargePP);
        }
        if btn!(b"Radial blur\0") {
            push(Cmd::RadialBlur);
        }
        if btn!(b"Breath fog\0") {
            push(Cmd::Breath);
        }
        if btn!(b"Blood: Human\0") {
            push(Cmd::BloodHuman);
        }
        if btn!(b"Blood: Covenant\0") {
            push(Cmd::BloodCov);
        }
        if btn!(b"Blood: Grunt\0") {
            push(Cmd::BloodGrunt);
        }
        if btn!(b"Blood: Brute\0") {
            push(Cmd::BloodBrute);
        }
    }

    // ---- Skulls: checkboxes, one per skull (hs:skull_enable). Any skull not listed can
    //      still be typed into the console: hs:skull_enable skull_<name> true
    if header!(b"Skulls\0", 0) {
        for (i, (label, name)) in SKULLS.iter().enumerate() {
            let mut on = SKULL_STATE[i].load(Ordering::Relaxed);
            let mut changed = false;
            if let Ok(l) = std::ffi::CString::new(*label) {
                guarded("skull checkbox", || changed = checkbox(l.as_ptr(), &mut on));
            }
            if changed {
                SKULL_STATE[i].store(on, Ordering::Relaxed);
                // Night vision is a render-gated skull (bit 40) read live from the sim skull
                // set, so we toggle it directly - HS `skull_enable false` fails to disable it.
                // Everything else still goes through hs:skull_enable.
                if *name == "skull_night_vision" {
                    push(Cmd::NightVision(on));
                } else {
                    crate::console::submit(format!(
                        "hs:skull_enable {} {}",
                        name,
                        if on { "true" } else { "false" }
                    ));
                }
            }
        }
    }

    // ---- Direct modifiers ----
    // Direct sim writes. The native hs cheat functions/globals are inert in this build, so
    // invulnerability instead resolves the player's Blam unit and sets the damage-core
    // "cannot take damage" flag directly, re-asserted each frame.
    if header!(b"Direct modifiers\0", 0) {
        let mut invuln = INVULN.load(Ordering::Relaxed);
        let mut ci = false;
        guarded("invuln", || {
            ci = checkbox(b"Invulnerability\0".as_ptr() as *const c_char, &mut invuln)
        });
        if ci {
            INVULN.store(invuln, Ordering::Relaxed);
            push(Cmd::Invuln(invuln));
        }
    }

    // ---- UI ----
    if header!(b"UI\0", 0) {
        if btn!(b"Toggle ImGui Input (cursor)\0") {
            push(Cmd::ImguiInput);
        }
        let con_open = SHOW_CONSOLE.load(Ordering::Relaxed);
        if btn!(if con_open { b"Hide console\0" } else { b"Show console\0" }) {
            SHOW_CONSOLE.store(!con_open, Ordering::Relaxed);
            if !con_open {
                // Opening: grab keyboard focus into the input on the next frame.
                unsafe { (*core::ptr::addr_of_mut!(CONSOLE)).reclaim_focus = true };
            }
        }
    }

    end();

    // Machinima Director window, toggled from the Timeline section.
    if SHOW_DIRECTOR.load(Ordering::Relaxed) {
        guarded("director window", || unsafe { draw_director_window() });
    }
    // Separate console window (log tail + command input box).
    if SHOW_CONSOLE.load(Ordering::Relaxed) {
        guarded("console window", || unsafe { draw_console_window() });
    }
}

/// In-game console: a tail of recent log lines plus an input box. Type a command (e.g.
/// `hs:skull_enable skull_third_person true`) and press Enter to run it via
/// ExecuteConsoleCommand. Needs ImGui input capture on (the "Toggle ImGui Input" button).
unsafe fn draw_console_window() {
    let begin: BeginFn = core::mem::transmute(base() + IMGUI_BEGIN);
    let end: EndFn = core::mem::transmute(base() + IMGUI_END);
    let text: TextFn = core::mem::transmute(base() + IMGUI_TEXT);
    let text_colored: TextColoredFn = core::mem::transmute(base() + IMGUI_TEXT_COLORED);
    let checkbox: CheckboxFn = core::mem::transmute(base() + IMGUI_CHECKBOX);
    let input: InputTextFn = core::mem::transmute(base() + IMGUI_INPUT_TEXT);
    let begin_child: BeginChildFn = core::mem::transmute(base() + IMGUI_BEGIN_CHILD);
    let end_child: EndChildFn = core::mem::transmute(base() + IMGUI_END_CHILD);
    let set_scroll: SetScrollHereYFn = core::mem::transmute(base() + IMGUI_SET_SCROLL_HERE_Y);
    let set_focus: SetKeyboardFocusHereFn =
        core::mem::transmute(base() + IMGUI_SET_KEYBOARD_FOCUS_HERE);

    let st = &mut *core::ptr::addr_of_mut!(CONSOLE);

    // First open: size the window once. SetNextWindowSize is inlined in this build, so we write the
    // NextWindowData fields on GImGui directly (guarded - harmless if the offsets are ever wrong).
    if !st.sized {
        st.sized = true;
        st.reclaim_focus = true;
        let (w, h) = crate::config::window_size();
        guarded("console size", || {
            let g = *((base() + GIMGUI_PTR) as *const usize);
            if g != 0 {
                *((g + IMGUI_NWD_SIZE_X) as *mut f32) = w;
                *((g + IMGUI_NWD_SIZE_Y) as *mut f32) = h;
                *((g + IMGUI_NWD_SIZE_COND) as *mut i32) = 4; // ImGuiCond_FirstUseEver
                *((g + IMGUI_NWD_FLAGS) as *mut i32) |= 2; // HasSize
            }
        });
    }

    let mut open = true;
    if begin(b"Huragok Console\0".as_ptr() as *const c_char, &mut open as *mut bool, 0) {
        // Toolbar: diagnostics toggle + a substring filter over the log.
        let mut show = crate::config::show_diag();
        let mut toggled = false;
        guarded("console diag toggle", || {
            if checkbox(b"show diagnostics\0".as_ptr() as *const c_char, &mut show) {
                toggled = true;
            }
        });
        if toggled {
            crate::config::set_show_diag(show);
        }
        let filter_buf = st.filter.as_mut_ptr() as *mut c_char;
        guarded("console filter", || {
            input(
                b"filter##filter\0".as_ptr() as *const c_char,
                filter_buf,
                CONSOLE_FILTER_CAP,
                0,
                core::ptr::null_mut(),
                core::ptr::null_mut(),
            );
        });
        let filter = read_cstr(st.filter.as_ptr(), CONSOLE_FILTER_CAP);
        let filter = filter.trim();

        // Scrollable log region that fills the window minus a footer for the input line.
        let log_size = ImVec2 { x: 0.0, y: -28.0 };
        if begin_child(b"##log\0".as_ptr() as *const c_char, &log_size, 1, 0) {
            let mut lines: Vec<(String, String)> = Vec::new();
            crate::log::recent_tagged(&mut lines, crate::config::scrollback());
            for (tag, line) in &lines {
                if !filter.is_empty() && !line.contains(filter) {
                    continue;
                }
                let Ok(t) = std::ffi::CString::new(line.as_str()) else {
                    continue;
                };
                let fmt = b"%s\0".as_ptr() as *const c_char;
                if COLORED_OK.load(Ordering::Relaxed) {
                    let [r, g, b, a] = crate::log::tag_rgba(tag);
                    let col = ImVec4 { x: r, y: g, z: b, w: a };
                    let ok = crate::seh::guard(|| text_colored(&col, fmt, t.as_ptr()));
                    if !ok {
                        COLORED_OK.store(false, Ordering::Relaxed);
                        crate::rep!("[panel] TextColored faulted; console falls back to plain text");
                        text(fmt, t.as_ptr());
                    }
                } else {
                    text(fmt, t.as_ptr());
                }
            }
            // Auto-follow only when already at the bottom, so scrolling up stays put.
            let g = *((base() + GIMGUI_PTR) as *const usize);
            if g != 0 {
                let cw = *((g + IMGUI_CTX_CURRENT_WINDOW) as *const usize);
                if cw != 0 {
                    let sy = *((cw + IMGUI_WIN_SCROLL_Y) as *const f32);
                    let smax = *((cw + IMGUI_WIN_SCROLLMAX_Y) as *const f32);
                    if sy >= smax - 1.0 {
                        set_scroll(1.0);
                    }
                }
            }
        }
        end_child();

        // Auto-focus the input on open (and after each submit) so you can just type.
        if st.reclaim_focus {
            guarded("console focus", || set_focus(0));
        }

        // Input box, pinned below the scroll region. The callback drives history (Up/Down) and
        // Tab-completion; Enter returns true.
        let buf = st.buf.as_mut_ptr() as *mut c_char;
        let cb_ptr = (console_cb as InputTextCallback) as usize as *mut c_void;
        let ud = core::ptr::addr_of_mut!(CONSOLE) as *mut c_void;
        let mut submitted = false;
        guarded("console input", || {
            submitted = input(
                b"##cmd\0".as_ptr() as *const c_char,
                buf,
                CONSOLE_BUF_CAP,
                IMGUI_INPUT_ENTER_RETURNS_TRUE
                    | IMGUI_INPUT_CALLBACK_COMPLETION
                    | IMGUI_INPUT_CALLBACK_HISTORY,
                cb_ptr,
                ud,
            );
        });
        st.reclaim_focus = false;

        if submitted {
            let s = read_cstr(st.buf.as_ptr(), CONSOLE_BUF_CAP).trim().to_string();
            if !s.is_empty() {
                crate::history::record(&s);
                crate::console::submit(s);
            }
            st.buf[0] = 0; // clear the box
            st.hist_pos = None;
            st.stash_len = 0;
            st.reclaim_focus = true; // keep the caret in the box so you can keep typing
        }
    }
    end();
    if !open {
        SHOW_CONSOLE.store(false, Ordering::Relaxed);
    }
}

/// A sparkline of recent FPS with a 60 FPS reference line. Uses the window draw list.
unsafe fn draw_fps_graph() {
    let inv: InvisibleFn = core::mem::transmute(base() + IMGUI_INVISIBLE_BUTTON);
    let add_rect: AddRectFn = core::mem::transmute(base() + IMGUI_DRAW_ADD_RECT_FILLED);
    let add_line: AddLineFn = core::mem::transmute(base() + IMGUI_DRAW_ADD_LINE);

    let g = *((base() + GIMGUI_PTR) as *const usize);
    if g == 0 {
        return;
    }
    let win = *((g + IMGUI_CTX_CURRENT_WINDOW) as *const usize);
    if win == 0 {
        return;
    }
    let dl = *((win + IMGUI_WIN_DRAWLIST) as *const usize) as *mut u8;
    if dl.is_null() {
        return;
    }

    let origin = *((win + IMGUI_WIN_CURSOR_POS) as *const ImVec2);
    let size = ImVec2 { x: 320.0, y: 40.0 };
    inv(b"##fps\0".as_ptr() as *const c_char, &size, 0);

    let x0 = origin.x + 4.0;
    let y0 = origin.y + 4.0;
    let w = size.x - 8.0;
    let h = size.y - 8.0;

    // Colours are 0xAABBGGRR.
    add_rect(dl, &ImVec2 { x: x0, y: y0 }, &ImVec2 { x: x0 + w, y: y0 + h }, 0xff20_2020, 4.0, 0);

    let mut buf = [0f32; crate::perf::SAMPLES];
    let n = crate::perf::samples(&mut buf);
    if n < 2 {
        return;
    }
    // Scale the y axis to whichever is larger: 120 FPS or the current peak (capped).
    let mut peak = 120.0f32;
    for &v in buf.iter().take(n) {
        if v > peak {
            peak = v;
        }
    }
    peak = peak.min(360.0);

    // 60 FPS reference line (dim).
    let ref_y = y0 + h - (60.0 / peak).clamp(0.0, 1.0) * h;
    add_line(dl, &ImVec2 { x: x0, y: ref_y }, &ImVec2 { x: x0 + w, y: ref_y }, 0xff40_4040, 1.0);

    // The FPS trace (green).
    let pt = |i: usize| -> ImVec2 {
        let fx = i as f32 / (n - 1) as f32;
        let fy = (buf[i] / peak).clamp(0.0, 1.0);
        ImVec2 { x: x0 + fx * w, y: y0 + h - fy * h }
    };
    for i in 1..n {
        let a = pt(i - 1);
        let b = pt(i);
        add_line(dl, &a, &b, 0xff5c_c85c, 1.5);
    }
}

/// Format seconds as `M:SS.s` for the timeline readouts.
fn fmt_time(s: f32) -> String {
    let s = s.max(0.0);
    let m = (s / 60.0) as u32;
    let r = s - (m * 60) as f32;
    format!("{m}:{r:04.1}")
}

/// Size the next window on first open (SetNextWindowSize is inlined in this build, so write the
/// NextWindowData fields on GImGui directly). Guarded by the caller.
unsafe fn set_next_window_size(w: f32, h: f32) {
    let g = *((base() + GIMGUI_PTR) as *const usize);
    if g != 0 {
        *((g + IMGUI_NWD_SIZE_X) as *mut f32) = w;
        *((g + IMGUI_NWD_SIZE_Y) as *mut f32) = h;
        *((g + IMGUI_NWD_SIZE_COND) as *mut i32) = 4; // ImGuiCond_FirstUseEver
        *((g + IMGUI_NWD_FLAGS) as *mut i32) |= 2; // HasSize
    }
}

static DIRECTOR_SIZED: AtomicBool = AtomicBool::new(false);

/// The machinima Director: a dedicated window to capture, time, ease, scrub, preview and play a
/// keyframed camera path. Styled to match the console (first-open sized, resizable, every call
/// guarded so a bad RVA degrades the feature instead of crashing the game).
unsafe fn draw_director_window() {
    let begin: BeginFn = core::mem::transmute(base() + IMGUI_BEGIN);
    let end: EndFn = core::mem::transmute(base() + IMGUI_END);
    let text: TextFn = core::mem::transmute(base() + IMGUI_TEXT);
    let text_colored: TextColoredFn = core::mem::transmute(base() + IMGUI_TEXT_COLORED);
    let button: ButtonFn = core::mem::transmute(base() + IMGUI_BUTTON);
    let checkbox: CheckboxFn = core::mem::transmute(base() + IMGUI_CHECKBOX);
    let slider: SliderFn = core::mem::transmute(base() + IMGUI_SLIDER_FLOAT);
    let separator: EndFn = core::mem::transmute(base() + IMGUI_SEPARATOR);
    let begin_child: BeginChildFn = core::mem::transmute(base() + IMGUI_BEGIN_CHILD);
    let end_child: EndChildFn = core::mem::transmute(base() + IMGUI_END_CHILD);
    let same_line_fn: SameLineFn = core::mem::transmute(base() + IMGUI_SAME_LINE);
    let push_color: PushStyleColorFn = core::mem::transmute(base() + IMGUI_PUSH_STYLE_COLOR);
    let pop_color: PopStyleColorFn = core::mem::transmute(base() + IMGUI_POP_STYLE_COLOR);

    let full = ImVec2 { x: -1.0, y: 0.0 };
    let accent = ImVec4 { x: 0.843, y: 0.467, z: 0.341, w: 1.0 }; // Claude tan/orange

    // Small guarded helpers so the body reads like a layout, not FFI.
    let line = |s: &str| {
        if let Ok(t) = std::ffi::CString::new(s) {
            text(b"%s\0".as_ptr() as *const c_char, t.as_ptr());
        }
    };
    let same_line = || guarded("director sameline", || same_line_fn(0.0, -1.0));
    let do_button = |label: *const c_char| -> bool {
        let mut clicked = false;
        guarded("director button", || clicked = button(label, &full));
        clicked
    };
    // A fixed-width button (for horizontal toolbars laid out with same_line).
    let wbutton = |label: *const c_char, w: f32| -> bool {
        let sz = ImVec2 { x: w, y: 0.0 };
        let mut clicked = false;
        guarded("director wbutton", || clicked = button(label, &sz));
        clicked
    };
    // A fixed-width button tinted with an accent colour (Button/Hovered/Active pushed then popped).
    let cbutton = |label: *const c_char, w: f32, col: [f32; 3]| -> bool {
        let base_c = ImVec4 { x: col[0], y: col[1], z: col[2], w: 1.0 };
        let hov = ImVec4 { x: (col[0] * 1.25).min(1.0), y: (col[1] * 1.25).min(1.0), z: (col[2] * 1.25).min(1.0), w: 1.0 };
        let act = ImVec4 { x: col[0] * 0.8, y: col[1] * 0.8, z: col[2] * 0.8, w: 1.0 };
        let sz = ImVec2 { x: w, y: 0.0 };
        let mut clicked = false;
        guarded("director cbutton", || {
            push_color(IMGUI_COL_BUTTON, &base_c);
            push_color(IMGUI_COL_BUTTON_HOVERED, &hov);
            push_color(IMGUI_COL_BUTTON_ACTIVE, &act);
            clicked = button(label, &sz);
            pop_color(3);
        });
        clicked
    };
    let do_check = |label: &[u8], v: &mut bool| -> bool {
        let mut ch = false;
        guarded("director check", || ch = checkbox(label.as_ptr() as *const c_char, v));
        ch
    };
    let slide = |label: *const c_char, val: &mut f32, min: f32, max: f32, fmt: *const c_char| -> bool {
        let mut ch = false;
        guarded("director slider", || {
            ch = slider(
                label,
                IMGUI_DATATYPE_FLOAT,
                val as *mut f32 as *mut c_void,
                &min as *const f32 as *const c_void,
                &max as *const f32 as *const c_void,
                fmt,
                0,
            )
        });
        ch
    };

    if !DIRECTOR_SIZED.swap(true, Ordering::Relaxed) {
        guarded("director size", || set_next_window_size(560.0, 620.0));
    }

    let snap = crate::paths::snapshot();

    let mut open = true;
    if begin(b"Huragok Director\0".as_ptr() as *const c_char, &mut open as *mut bool, 0) {
        guarded("director title", || {
            text_colored(&accent, b"%s\0".as_ptr() as *const c_char, b"MACHINIMA DIRECTOR\0".as_ptr() as *const c_char)
        });

        // ---- Transport toolbar (horizontal, colour-coded like an editor) ----
        line(&format!(
            "{} / {}     {} keyframes     {}",
            fmt_time(snap.playhead),
            fmt_time(snap.total),
            snap.kfs.len(),
            snap.mode.label(),
        ));
        if snap.countdown > 0.0 {
            guarded("director countdown", || {
                text_colored(
                    &accent,
                    b"%s\0".as_ptr() as *const c_char,
                    std::ffi::CString::new(format!("recording in {:.0}...", snap.countdown.ceil()))
                        .unwrap_or_default()
                        .as_ptr(),
                )
            });
        }
        if wbutton(b"|<\0".as_ptr() as *const c_char, 34.0) {
            crate::paths::scrub(0.0);
        }
        same_line();
        let play_clicked = if snap.playing {
            cbutton(b"|| Pause\0".as_ptr() as *const c_char, 96.0, [0.72, 0.52, 0.20])
        } else {
            cbutton(b"|> Play\0".as_ptr() as *const c_char, 96.0, [0.22, 0.55, 0.30])
        };
        if play_clicked {
            crate::paths::toggle_play();
        }
        same_line();
        if cbutton(b"[] Stop\0".as_ptr() as *const c_char, 82.0, [0.62, 0.24, 0.24]) {
            crate::paths::stop();
        }
        same_line();
        if let Ok(cs) = std::ffi::CString::new(format!("Mode: {}", snap.mode.label())) {
            if wbutton(cs.as_ptr(), 140.0) {
                crate::paths::cycle_mode();
            }
        }
        let mut speed = snap.speed;
        if slide(b"Speed\0".as_ptr() as *const c_char, &mut speed, 0.1, 4.0, b"%.2fx\0".as_ptr() as *const c_char) {
            crate::paths::set_speed(speed);
        }

        // ---- Track + scrub ----
        guarded("director track", || draw_track(&snap));
        if snap.total > 0.0 {
            let mut ph = snap.playhead;
            if slide(b"Scrub\0".as_ptr() as *const c_char, &mut ph, 0.0, snap.total, b"%.1f s\0".as_ptr() as *const c_char) {
                crate::paths::scrub(ph);
            }
        }

        guarded("director sep1", || separator());

        // ---- Keyframe list ----
        let list_size = ImVec2 { x: 0.0, y: 150.0 };
        let mut child_ok = false;
        guarded("director list begin", || {
            child_ok = begin_child(b"##kflist\0".as_ptr() as *const c_char, &list_size, 1, 0)
        });
        if child_ok {
            if snap.kfs.is_empty() {
                line("No keyframes. Fly the free-cam (INSERT) and Add.");
            }
            for (i, k) in snap.kfs.iter().enumerate() {
                let mark = if i == snap.sel { ">" } else { " " };
                let lbl = format!(
                    "{} #{:<2} @{}  travel {:.1}s  hold {:.1}s  {}##kf{}",
                    mark,
                    i + 1,
                    fmt_time(k.start),
                    k.travel,
                    k.hold,
                    k.ease.label(),
                    i
                );
                if let Ok(cs) = std::ffi::CString::new(lbl) {
                    let clicked = if i == snap.sel {
                        cbutton(cs.as_ptr(), -1.0, [0.35, 0.30, 0.22]) // selected row tinted
                    } else {
                        do_button(cs.as_ptr())
                    };
                    if clicked {
                        crate::paths::select(i);
                    }
                }
            }
        }
        guarded("director list end", || end_child());

        // ---- Inspector for the selected keyframe ----
        guarded("director sep2", || separator());
        if let Some(k) = snap.kfs.get(snap.sel) {
            line(&format!("Keyframe {} / {}", snap.sel + 1, snap.kfs.len()));
            line(&format!(
                "pos ({:.0}, {:.0}, {:.0})   yaw {:.0}  pitch {:.0}   fov {:.0}",
                k.x, k.y, k.z, k.yaw, k.pitch, k.fov
            ));
            let mut travel = k.travel;
            if slide(b"Travel (s)\0".as_ptr() as *const c_char, &mut travel, 0.0, 15.0, b"%.2f\0".as_ptr() as *const c_char) {
                crate::paths::set_travel(snap.sel, travel);
            }
            let mut hold = k.hold;
            if slide(b"Hold (s)\0".as_ptr() as *const c_char, &mut hold, 0.0, 15.0, b"%.2f\0".as_ptr() as *const c_char) {
                crate::paths::set_hold(snap.sel, hold);
            }
            let mut dil = k.dilation;
            if slide(b"Time dilation\0".as_ptr() as *const c_char, &mut dil, 0.05, 4.0, b"%.2fx\0".as_ptr() as *const c_char) {
                crate::paths::set_dilation(snap.sel, dil);
            }
            if let Ok(cs) = std::ffi::CString::new(format!("Ease: {}", k.ease.label())) {
                if wbutton(cs.as_ptr(), 160.0) {
                    crate::paths::cycle_ease(snap.sel);
                }
            }
            let bw = 128.0;
            if wbutton(b"Go to\0".as_ptr() as *const c_char, bw) {
                crate::paths::goto(snap.sel);
            }
            same_line();
            if wbutton(b"Re-capture\0".as_ptr() as *const c_char, bw) {
                crate::paths::recapture(snap.sel);
            }
            if wbutton(b"Insert after\0".as_ptr() as *const c_char, bw) {
                crate::paths::insert_after(snap.sel);
            }
            same_line();
            if cbutton(b"Delete\0".as_ptr() as *const c_char, bw, [0.62, 0.24, 0.24]) {
                crate::paths::delete(snap.sel);
            }
            if wbutton(b"Move <\0".as_ptr() as *const c_char, 61.0) {
                crate::paths::move_kf(snap.sel, -1);
            }
            same_line();
            if wbutton(b"Move >\0".as_ptr() as *const c_char, 61.0) {
                crate::paths::move_kf(snap.sel, 1);
            }
        }

        // ---- Capture + record helpers ----
        guarded("director sep3", || separator());
        if cbutton(b"+ Add keyframe (current view)\0".as_ptr() as *const c_char, 260.0, [0.30, 0.50, 0.72]) {
            crate::paths::add();
        }
        let mut hide = snap.hide_ui;
        if do_check(b"Hide UI during playback\0", &mut hide) {
            crate::paths::set_hide_ui(hide);
        }
        let mut cd = snap.countdown_on;
        if do_check(b"3-2-1 countdown before playback\0", &mut cd) {
            crate::paths::set_countdown_on(cd);
        }

        // ---- Save / load ----
        guarded("director sep4", || separator());
        if wbutton(b"Save\0".as_ptr() as *const c_char, 90.0) {
            crate::paths::save();
        }
        same_line();
        if wbutton(b"Load\0".as_ptr() as *const c_char, 90.0) {
            crate::paths::load();
        }
        same_line();
        if cbutton(b"Clear all\0".as_ptr() as *const c_char, 100.0, [0.62, 0.24, 0.24]) {
            crate::paths::clear();
        }
    }
    end();
    if !open {
        SHOW_DIRECTOR.store(false, Ordering::Relaxed);
    }
}

/// Draw the timeline track: a bar with time ticks, a dwell block + marker per keyframe positioned
/// by real time, the selected marker highlighted, and the playhead. Uses the window draw list.
unsafe fn draw_track(snap: &crate::paths::Snapshot) {
    let inv: InvisibleFn = core::mem::transmute(base() + IMGUI_INVISIBLE_BUTTON);
    let add_rect: AddRectFn = core::mem::transmute(base() + IMGUI_DRAW_ADD_RECT_FILLED);
    let add_line: AddLineFn = core::mem::transmute(base() + IMGUI_DRAW_ADD_LINE);
    let add_circle: AddCircleFn = core::mem::transmute(base() + IMGUI_DRAW_ADD_CIRCLE_FILLED);

    let g = *((base() + GIMGUI_PTR) as *const usize);
    if g == 0 {
        return;
    }
    let win = *((g + IMGUI_CTX_CURRENT_WINDOW) as *const usize);
    if win == 0 {
        return;
    }
    let dl = *((win + IMGUI_WIN_DRAWLIST) as *const usize) as *mut u8;
    if dl.is_null() {
        return;
    }

    // Reserve the track area so following widgets do not overlap it. Span the full content width.
    let origin = *((win + IMGUI_WIN_CURSOR_POS) as *const ImVec2);
    let content_max_x = *((win + IMGUI_WIN_CONTENT_MAX_X) as *const f32);
    let avail = (content_max_x - origin.x).max(64.0);
    let size = ImVec2 { x: avail, y: 52.0 };
    inv(b"##track\0".as_ptr() as *const c_char, &size, 0);

    let x0 = origin.x + 4.0;
    let y0 = origin.y + 6.0;
    let w = size.x - 8.0;
    let h = 34.0;

    // Colours are 0xAABBGGRR.
    add_rect(dl, &ImVec2 { x: x0, y: y0 }, &ImVec2 { x: x0 + w, y: y0 + h }, 0xff20_2020, 4.0, 0);

    let total = snap.total.max(0.0001);
    // Time ruler ticks below the bar.
    let step = if total <= 10.0 { 1.0 } else if total <= 30.0 { 5.0 } else { 10.0 };
    let mut tt = 0.0f32;
    while tt <= total {
        let x = x0 + (tt / total) * w;
        add_line(dl, &ImVec2 { x, y: y0 + h }, &ImVec2 { x, y: y0 + h + 4.0 }, 0xff40_4040, 1.0);
        tt += step;
    }

    let cy = y0 + h * 0.5;
    for (i, k) in snap.kfs.iter().enumerate() {
        let sx = x0 + (k.start / total) * w;
        // Dwell block for a hold.
        if k.hold > 0.0 {
            let ex = x0 + ((k.start + k.hold) / total) * w;
            add_rect(dl, &ImVec2 { x: sx, y: y0 + h * 0.30 }, &ImVec2 { x: ex, y: y0 + h * 0.70 }, 0x8050_c8ff, 2.0, 0);
        }
        let (col, r) = if i == snap.sel { (0xff57_77d7u32, 6.5f32) } else { (0xff50_c8ffu32, 5.0f32) };
        add_circle(dl, &ImVec2 { x: sx, y: cy }, r, col, 14);
    }

    let px = x0 + (snap.playhead / total).clamp(0.0, 1.0) * w;
    add_line(dl, &ImVec2 { x: px, y: y0 - 2.0 }, &ImVec2 { x: px, y: y0 + h + 2.0 }, 0xff50_50ff, 2.0);
}
