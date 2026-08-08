//! Keyframed camera paths for machinima: capture POVs and play a time-parameterized Catmull-Rom
//! spline through them. Each keyframe carries its own `travel` time (seconds from the previous
//! keyframe), a `hold`/dwell, an `ease` curve for the move into it, and an optional time-dilation
//! target so a shot can ramp into slow motion. Playback is driven by real wall-clock dt, so it
//! runs at a consistent speed regardless of frame rate. The `Director` window (see `hooks::imgui`)
//! is the front-end; this module owns the model, playback and on-disk persistence.

use std::sync::Mutex;
use std::time::Instant;

use crate::cmd::{push, Cmd};
use crate::state::cam;

const MAX_KF: usize = 32;
const FILE: &str = "huragok_path.txt";

/// Easing applied to the `u` parameter (0..1) of the move *into* a keyframe.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Ease {
    Linear,
    In,
    Out,
    InOut,
}

impl Ease {
    fn apply(self, u: f64) -> f64 {
        let u = u.clamp(0.0, 1.0);
        match self {
            Ease::Linear => u,
            Ease::In => u * u,
            Ease::Out => {
                let a = 1.0 - u;
                1.0 - a * a
            }
            Ease::InOut => u * u * (3.0 - 2.0 * u),
        }
    }
    pub fn as_u8(self) -> u8 {
        match self {
            Ease::Linear => 0,
            Ease::In => 1,
            Ease::Out => 2,
            Ease::InOut => 3,
        }
    }
    fn from_u8(n: u8) -> Ease {
        match n {
            1 => Ease::In,
            2 => Ease::Out,
            3 => Ease::InOut,
            _ => Ease::Linear,
        }
    }
    /// Cycle to the next curve (for the one-button ease selector).
    pub fn next(self) -> Ease {
        Ease::from_u8((self.as_u8() + 1) % 4)
    }
    pub fn label(self) -> &'static str {
        match self {
            Ease::Linear => "linear",
            Ease::In => "ease-in",
            Ease::Out => "ease-out",
            Ease::InOut => "ease-in-out",
        }
    }
}

/// Playback direction/looping behaviour.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum PlayMode {
    Once,
    Loop,
    PingPong,
}

impl PlayMode {
    pub fn as_u8(self) -> u8 {
        match self {
            PlayMode::Once => 0,
            PlayMode::Loop => 1,
            PlayMode::PingPong => 2,
        }
    }
    fn from_u8(n: u8) -> PlayMode {
        match n {
            1 => PlayMode::Loop,
            2 => PlayMode::PingPong,
            _ => PlayMode::Once,
        }
    }
    pub fn next(self) -> PlayMode {
        PlayMode::from_u8((self.as_u8() + 1) % 3)
    }
    pub fn label(self) -> &'static str {
        match self {
            PlayMode::Once => "once",
            PlayMode::Loop => "loop",
            PlayMode::PingPong => "ping-pong",
        }
    }
}

#[derive(Clone, Copy)]
struct Kf {
    x: f64,
    y: f64,
    z: f64,
    pitch: f64,
    yaw: f64,
    roll: f64,
    fov: f32,
    travel: f32, // seconds to move into this keyframe from the previous (ignored for #0)
    hold: f32,   // seconds to dwell once arrived
    ease: Ease,  // easing of the move into this keyframe
    dilation: f32, // time-dilation target at this keyframe (1.0 = normal speed)
}

impl Kf {
    fn from_cam() -> Kf {
        let s = cam();
        Kf {
            x: s.x,
            y: s.y,
            z: s.z,
            pitch: s.pitch,
            yaw: s.yaw,
            roll: s.roll,
            fov: s.fov,
            travel: 2.0,
            hold: 0.0,
            ease: Ease::InOut,
            dilation: 1.0,
        }
    }
}

/// A sampled point on the path (what playback / scrub / preview writes into the camera).
#[derive(Clone, Copy)]
struct Pose {
    x: f64,
    y: f64,
    z: f64,
    pitch: f64,
    yaw: f64,
    roll: f64,
    fov: f32,
    dilation: f32,
}

struct PathState {
    kf: Vec<Kf>,
    playing: bool,
    playhead: f32, // seconds into the sequence
    speed: f32,
    dir: f32, // +1 forward, -1 backward (ping-pong)
    mode: PlayMode,
    sel: usize,
    last_tick: Option<Instant>,
    countdown: f32,        // seconds remaining before playback actually advances
    countdown_on: bool,    // arm a 3-2-1 countdown when playback starts
    hide_ui: bool,         // hide the panel/Director while playing, for clean captures
    last_dilation: f32,    // last time-dilation value pushed to the game (avoids spamming)
}

static PATH: Mutex<PathState> = Mutex::new(PathState {
    kf: Vec::new(),
    playing: false,
    playhead: 0.0,
    speed: 1.0,
    dir: 1.0,
    mode: PlayMode::Once,
    sel: 0,
    last_tick: None,
    countdown: 0.0,
    countdown_on: false,
    hide_ui: false,
    last_dilation: 1.0,
});

fn lock() -> std::sync::MutexGuard<'static, PathState> {
    PATH.lock().unwrap_or_else(|e| e.into_inner())
}

fn catmull_rom(p0: f64, p1: f64, p2: f64, p3: f64, u: f64) -> f64 {
    let u2 = u * u;
    let u3 = u2 * u;
    0.5 * (2.0 * p1
        + (-p0 + p2) * u
        + (2.0 * p0 - 5.0 * p1 + 4.0 * p2 - p3) * u2
        + (-p0 + 3.0 * p1 - 3.0 * p2 + p3) * u3)
}

// ---- timeline math ---------------------------------------------------------------------------

/// Total length of the sequence in seconds: every hold, plus every travel between keyframes.
fn total_time(p: &PathState) -> f32 {
    let mut t = 0.0;
    for (i, k) in p.kf.iter().enumerate() {
        if i > 0 {
            t += k.travel.max(0.0);
        }
        t += k.hold.max(0.0);
    }
    t
}

/// The moment we arrive at keyframe `i` (start of its hold), in seconds.
fn arrival_time(p: &PathState, i: usize) -> f32 {
    let mut t = 0.0;
    for (j, k) in p.kf.iter().enumerate().take(i + 1) {
        if j > 0 {
            t += k.travel.max(0.0);
        }
        if j == i {
            break;
        }
        t += k.hold.max(0.0);
    }
    t
}

/// Sample the pose at `time` seconds. Holds return the exact keyframe; travels interpolate a
/// Catmull-Rom spline with the destination keyframe's easing. Dilation lerps the same way.
fn sample(p: &PathState, time: f32) -> Option<Pose> {
    let n = p.kf.len();
    if n == 0 {
        return None;
    }
    let at = |idx: isize| -> Kf {
        let j = idx.clamp(0, (n - 1) as isize) as usize;
        p.kf[j]
    };
    let mk = |k: Kf| Pose {
        x: k.x,
        y: k.y,
        z: k.z,
        pitch: k.pitch,
        yaw: k.yaw,
        roll: k.roll,
        fov: k.fov,
        dilation: k.dilation,
    };
    if n == 1 {
        return Some(mk(p.kf[0]));
    }
    let total = total_time(p);
    let time = time.clamp(0.0, total);

    let mut t = 0.0f32;
    // Hold at keyframe 0.
    let h0 = p.kf[0].hold.max(0.0);
    if time <= t + h0 {
        return Some(mk(p.kf[0]));
    }
    t += h0;
    for i in 1..n {
        let travel = p.kf[i].travel.max(0.0);
        // Travel from kf[i-1] to kf[i].
        if time <= t + travel {
            let raw = if travel > 0.0 { (time - t) / travel } else { 1.0 };
            let u = p.kf[i].ease.apply(raw as f64);
            let (k0, k1, k2, k3) = (
                at(i as isize - 2),
                at(i as isize - 1),
                at(i as isize),
                at(i as isize + 1),
            );
            let d0 = k1.dilation;
            let d1 = k2.dilation;
            return Some(Pose {
                x: catmull_rom(k0.x, k1.x, k2.x, k3.x, u),
                y: catmull_rom(k0.y, k1.y, k2.y, k3.y, u),
                z: catmull_rom(k0.z, k1.z, k2.z, k3.z, u),
                pitch: catmull_rom(k0.pitch, k1.pitch, k2.pitch, k3.pitch, u),
                yaw: catmull_rom(k0.yaw, k1.yaw, k2.yaw, k3.yaw, u),
                roll: catmull_rom(k0.roll, k1.roll, k2.roll, k3.roll, u),
                fov: catmull_rom(k0.fov as f64, k1.fov as f64, k2.fov as f64, k3.fov as f64, u)
                    as f32,
                dilation: d0 + (d1 - d0) * u as f32,
            });
        }
        t += travel;
        // Hold at kf[i].
        let hold = p.kf[i].hold.max(0.0);
        if time <= t + hold {
            return Some(mk(p.kf[i]));
        }
        t += hold;
    }
    Some(mk(p.kf[n - 1]))
}

/// Whether any keyframe drives time dilation (so playback only touches slomo when asked to).
fn uses_dilation(p: &PathState) -> bool {
    p.kf.iter().any(|k| (k.dilation - 1.0).abs() > 0.001)
}

/// Write a sampled pose into the shared camera state, and drive time dilation if the path uses it.
fn apply(p: &mut PathState, pose: Pose) {
    {
        let mut s = cam();
        s.x = pose.x;
        s.y = pose.y;
        s.z = pose.z;
        s.pitch = pose.pitch;
        s.yaw = pose.yaw;
        s.roll = pose.roll;
        s.fov = pose.fov;
        s.freecam = true; // playback / preview drives the free-cam POV
    }
    if uses_dilation(p) && (pose.dilation - p.last_dilation).abs() > 0.01 {
        p.last_dilation = pose.dilation;
        push(Cmd::Slomo(pose.dilation.clamp(0.05, 4.0)));
    }
}

// ---- queries (for the Director UI) -----------------------------------------------------------

/// A keyframe as the UI sees it, with its computed arrival time on the timeline.
#[derive(Clone, Copy)]
pub struct KfView {
    pub x: f64,
    pub y: f64,
    pub z: f64,
    pub pitch: f64,
    pub yaw: f64,
    pub roll: f64,
    pub fov: f32,
    pub travel: f32,
    pub hold: f32,
    pub ease: Ease,
    pub dilation: f32,
    pub start: f32, // arrival time (seconds)
}

/// An immutable snapshot of the whole path for one UI frame (so the UI never holds the lock).
pub struct Snapshot {
    pub kfs: Vec<KfView>,
    pub total: f32,
    pub playhead: f32,
    pub playing: bool,
    pub sel: usize,
    pub mode: PlayMode,
    pub speed: f32,
    pub countdown: f32,
    pub countdown_on: bool,
    pub hide_ui: bool,
}

pub fn snapshot() -> Snapshot {
    let p = lock();
    let total = total_time(&p);
    let kfs = p
        .kf
        .iter()
        .enumerate()
        .map(|(i, k)| KfView {
            x: k.x,
            y: k.y,
            z: k.z,
            pitch: k.pitch,
            yaw: k.yaw,
            roll: k.roll,
            fov: k.fov,
            travel: k.travel,
            hold: k.hold,
            ease: k.ease,
            dilation: k.dilation,
            start: arrival_time(&p, i),
        })
        .collect();
    Snapshot {
        kfs,
        total,
        playhead: p.playhead,
        playing: p.playing,
        sel: p.sel,
        mode: p.mode,
        speed: p.speed,
        countdown: p.countdown,
        countdown_on: p.countdown_on,
        hide_ui: p.hide_ui,
    }
}

/// Number of captured keyframes.
pub fn count() -> usize {
    lock().kf.len()
}

/// True while playing (and past any countdown). The UI uses this to hide itself if asked.
pub fn is_playing() -> bool {
    let p = lock();
    p.playing && p.countdown <= 0.0
}

pub fn hide_ui_during_playback() -> bool {
    let p = lock();
    // Keep the UI (and its countdown readout) visible through the 3-2-1; hide only once the shot runs.
    p.hide_ui && p.playing && p.countdown <= 0.0
}

// ---- editing ops -----------------------------------------------------------------------------

/// Capture the current camera POV as a new keyframe appended to the end (max 32).
pub fn add() {
    let kf = Kf::from_cam();
    let mut p = lock();
    if p.kf.len() >= MAX_KF {
        drop(p);
        crate::rep!("[path] keyframe limit ({MAX_KF}) reached");
        return;
    }
    p.kf.push(kf);
    p.sel = p.kf.len() - 1;
    let n = p.kf.len();
    drop(p);
    crate::rep!("[path] keyframe {n} captured");
}

/// Capture the current camera POV as a keyframe inserted after index `i`.
pub fn insert_after(i: usize) {
    let kf = Kf::from_cam();
    let mut p = lock();
    if p.kf.len() >= MAX_KF {
        drop(p);
        crate::rep!("[path] keyframe limit ({MAX_KF}) reached");
        return;
    }
    let at = (i + 1).min(p.kf.len());
    p.kf.insert(at, kf);
    p.sel = at;
    drop(p);
    crate::rep!("[path] keyframe inserted at {}", at + 1);
}

/// Delete keyframe `i`.
pub fn delete(i: usize) {
    let mut p = lock();
    if i >= p.kf.len() {
        return;
    }
    p.kf.remove(i);
    if p.sel >= p.kf.len() {
        p.sel = p.kf.len().saturating_sub(1);
    }
    drop(p);
    crate::rep!("[path] keyframe {} deleted", i + 1);
}

/// Move keyframe `i` by `delta` (-1 earlier, +1 later).
pub fn move_kf(i: usize, delta: isize) {
    let mut p = lock();
    let n = p.kf.len();
    if i >= n {
        return;
    }
    let j = (i as isize + delta).clamp(0, n as isize - 1) as usize;
    if j == i {
        return;
    }
    let k = p.kf.remove(i);
    p.kf.insert(j, k);
    p.sel = j;
}

/// Re-capture keyframe `i`'s pose from the current camera (keeps its timing).
pub fn recapture(i: usize) {
    let s = cam();
    let (x, y, z, pitch, yaw, roll, fov) = (s.x, s.y, s.z, s.pitch, s.yaw, s.roll, s.fov);
    drop(s);
    let mut p = lock();
    if let Some(k) = p.kf.get_mut(i) {
        k.x = x;
        k.y = y;
        k.z = z;
        k.pitch = pitch;
        k.yaw = yaw;
        k.roll = roll;
        k.fov = fov;
        drop(p);
        crate::rep!("[path] keyframe {} re-captured", i + 1);
    }
}

pub fn select(i: usize) {
    let mut p = lock();
    if i < p.kf.len() {
        p.sel = i;
    }
}

/// Jump the camera to keyframe `i` (preview its framing); stops playback.
pub fn goto(i: usize) {
    let mut p = lock();
    if i >= p.kf.len() {
        return;
    }
    p.sel = i;
    p.playing = false;
    p.playhead = arrival_time(&p, i);
    let pose = sample(&p, p.playhead);
    if let Some(pose) = pose {
        apply(&mut p, pose);
    }
}

pub fn set_travel(i: usize, v: f32) {
    let mut p = lock();
    if let Some(k) = p.kf.get_mut(i) {
        k.travel = v.max(0.0);
    }
}
pub fn set_hold(i: usize, v: f32) {
    let mut p = lock();
    if let Some(k) = p.kf.get_mut(i) {
        k.hold = v.max(0.0);
    }
}
pub fn set_dilation(i: usize, v: f32) {
    let mut p = lock();
    if let Some(k) = p.kf.get_mut(i) {
        k.dilation = v.clamp(0.05, 4.0);
    }
}
pub fn cycle_ease(i: usize) {
    let mut p = lock();
    if let Some(k) = p.kf.get_mut(i) {
        k.ease = k.ease.next();
    }
}

/// Clear all keyframes and stop playback.
pub fn clear() {
    let mut p = lock();
    p.kf.clear();
    p.playing = false;
    p.playhead = 0.0;
    p.sel = 0;
    drop(p);
    crate::rep!("[path] cleared");
}

// ---- transport -------------------------------------------------------------------------------

/// Start playback from the current playhead (needs at least 2 keyframes). Arms the countdown if on.
pub fn play() {
    let mut p = lock();
    if p.kf.len() < 2 {
        drop(p);
        crate::rep!("[path] need at least 2 keyframes");
        return;
    }
    let total = total_time(&p);
    if p.playhead >= total {
        p.playhead = 0.0;
    }
    p.playing = true;
    p.dir = 1.0;
    p.last_tick = None;
    p.countdown = if p.countdown_on { 3.0 } else { 0.0 };
    {
        cam().freecam = true;
    }
    drop(p);
    crate::rep!("[path] playback start");
}

pub fn pause() {
    let mut p = lock();
    p.playing = false;
    drop(p);
    crate::rep!("[path] paused");
}

/// Stop and rewind to the start; restores normal time dilation if the path was ramping it.
pub fn stop() {
    let mut p = lock();
    p.playing = false;
    p.playhead = 0.0;
    p.countdown = 0.0;
    let restore = uses_dilation(&p) && (p.last_dilation - 1.0).abs() > 0.01;
    p.last_dilation = 1.0;
    drop(p);
    if restore {
        push(Cmd::Slomo(1.0));
    }
    crate::rep!("[path] stopped");
}

/// Ctrl+J: toggle between play and pause.
pub fn toggle_play() {
    let playing = { lock().playing };
    if playing {
        pause();
    } else {
        play();
    }
}

pub fn set_speed(v: f32) {
    lock().speed = v.clamp(0.05, 8.0);
}
pub fn cycle_mode() {
    let mut p = lock();
    p.mode = p.mode.next();
}
pub fn set_countdown_on(on: bool) {
    lock().countdown_on = on;
}
pub fn set_hide_ui(on: bool) {
    lock().hide_ui = on;
}

/// Scrub the playhead to `time` seconds and preview that pose live (pauses playback).
pub fn scrub(time: f32) {
    let mut p = lock();
    p.playing = false;
    let total = total_time(&p);
    p.playhead = time.clamp(0.0, total);
    let ph = p.playhead;
    if let Some(pose) = sample(&p, ph) {
        apply(&mut p, pose);
    }
}

/// Advance playback by real elapsed time and write the interpolated POV. Call every frame.
pub fn update() {
    let mut p = lock();
    if !p.playing {
        p.last_tick = None;
        return;
    }
    let now = Instant::now();
    let dt = p
        .last_tick
        .map(|l| now.duration_since(l).as_secs_f32())
        .unwrap_or(0.0)
        .clamp(0.0, 0.1);
    p.last_tick = Some(now);

    // Hold the first frame(s) for the countdown, showing the pre-roll pose.
    if p.countdown > 0.0 {
        p.countdown -= dt;
        let ph = p.playhead;
        if let Some(pose) = sample(&p, ph) {
            apply(&mut p, pose);
        }
        return;
    }

    let total = total_time(&p);
    if total <= 0.0 || p.kf.len() < 2 {
        p.playing = false;
        return;
    }

    p.playhead += dt * p.speed * p.dir;

    match p.mode {
        PlayMode::Once => {
            if p.playhead >= total {
                p.playhead = total;
                p.playing = false;
            }
        }
        PlayMode::Loop => {
            if p.playhead >= total {
                p.playhead -= total;
            } else if p.playhead < 0.0 {
                p.playhead += total;
            }
        }
        PlayMode::PingPong => {
            if p.playhead >= total {
                p.playhead = total - (p.playhead - total);
                p.dir = -1.0;
            } else if p.playhead <= 0.0 {
                p.playhead = -p.playhead;
                p.dir = 1.0;
            }
        }
    }
    p.playhead = p.playhead.clamp(0.0, total);

    let done = !p.playing;
    let ph = p.playhead;
    if let Some(pose) = sample(&p, ph) {
        apply(&mut p, pose);
    }
    if done {
        // Restore normal time dilation at the end of a one-shot play.
        if uses_dilation(&p) {
            p.last_dilation = 1.0;
            drop(p);
            push(Cmd::Slomo(1.0));
        } else {
            drop(p);
        }
        crate::rep!("[path] playback complete");
    }
}

// ---- persistence -----------------------------------------------------------------------------

fn path() -> Option<std::path::PathBuf> {
    Some(crate::log::exe_dir()?.join(FILE))
}

/// Save the current path to `huragok_path.txt` next to the exe (hand-rolled, no deps).
pub fn save() {
    let p = lock();
    let mut out = String::from("# huragok camera path\n");
    out.push_str(&format!("meta mode={} speed={:.3}\n", p.mode.as_u8(), p.speed));
    for k in &p.kf {
        out.push_str(&format!(
            "kf {:.4} {:.4} {:.4} {:.4} {:.4} {:.4} {:.3} {:.3} {:.3} {} {:.3}\n",
            k.x,
            k.y,
            k.z,
            k.pitch,
            k.yaw,
            k.roll,
            k.fov,
            k.travel,
            k.hold,
            k.ease.as_u8(),
            k.dilation
        ));
    }
    let n = p.kf.len();
    drop(p);
    let Some(path) = path() else { return };
    match std::fs::write(&path, out) {
        Ok(_) => crate::rep!("[path] saved {n} keyframe(s) to {FILE}"),
        Err(e) => crate::rep!("[path] save failed: {e}"),
    }
}

/// Load a path from `huragok_path.txt`, replacing the current one.
pub fn load() {
    let Some(path) = path() else { return };
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) => {
            crate::rep!("[path] load failed: {e}");
            return;
        }
    };
    let mut kf = Vec::new();
    let mut mode = PlayMode::Once;
    let mut speed = 1.0f32;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut it = line.split_whitespace();
        match it.next() {
            Some("meta") => {
                for tok in it {
                    if let Some(v) = tok.strip_prefix("mode=") {
                        if let Ok(n) = v.parse::<u8>() {
                            mode = PlayMode::from_u8(n);
                        }
                    } else if let Some(v) = tok.strip_prefix("speed=") {
                        if let Ok(n) = v.parse::<f32>() {
                            speed = n.clamp(0.05, 8.0);
                        }
                    }
                }
            }
            Some("kf") => {
                let f: Vec<f64> = it.filter_map(|t| t.parse::<f64>().ok()).collect();
                if f.len() >= 11 && kf.len() < MAX_KF {
                    kf.push(Kf {
                        x: f[0],
                        y: f[1],
                        z: f[2],
                        pitch: f[3],
                        yaw: f[4],
                        roll: f[5],
                        fov: f[6] as f32,
                        travel: f[7] as f32,
                        hold: f[8] as f32,
                        ease: Ease::from_u8(f[9] as u8),
                        dilation: f[10] as f32,
                    });
                }
            }
            _ => {}
        }
    }
    let n = kf.len();
    let mut p = lock();
    p.kf = kf;
    p.mode = mode;
    p.speed = speed;
    p.playing = false;
    p.playhead = 0.0;
    p.sel = 0;
    drop(p);
    crate::rep!("[path] loaded {n} keyframe(s) from {FILE}");
}
