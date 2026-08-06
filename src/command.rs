//! Console command registry: the `huragok <name>` builtins as a static table (name + synonyms +
//! help + handler). `help` and Tab-completion both derive from this one source, so they can never
//! drift from the actual command set. Dispatched on the game thread from `pawn::run_console_line`.

/// One `huragok` builtin.
pub struct Builtin {
    pub name: &'static str,
    pub aliases: &'static [&'static str],
    pub help: &'static str,
    pub handler: fn(pc: *mut u8, args: &str),
}

pub static BUILTINS: &[Builtin] = &[
    Builtin { name: "possess", aliases: &["spectate"], help: "possess the enemy you're aiming at", handler: c_possess },
    Builtin { name: "control", aliases: &["drive"], help: "take full native control of the possessed unit", handler: c_control },
    Builtin { name: "release", aliases: &["unpossess"], help: "release possession", handler: c_release },
    Builtin { name: "ai", aliases: &[], help: "ai <on|off> - toggle the possessed unit's AI", handler: c_ai },
    Builtin { name: "view", aliases: &[], help: "view <first|third|toggle> - camera perspective", handler: c_view },
    Builtin { name: "diagunit", aliases: &[], help: "dump the possessed unit's fields", handler: c_diagunit },
    Builtin { name: "diagweapon", aliases: &[], help: "dump the possessed unit's weapon fields", handler: c_diagweapon },
    Builtin { name: "dump", aliases: &["refs"], help: "dump reflected object references", handler: c_dump },
    Builtin { name: "run", aliases: &[], help: "re-run huragok_cmds.txt now", handler: c_run },
    Builtin { name: "diag", aliases: &[], help: "diag <on|off|toggle> - show/hide diagnostic log tags", handler: c_diag },
    Builtin { name: "reload", aliases: &[], help: "reload huragok.ini", handler: c_reload },
    Builtin { name: "help", aliases: &[], help: "list the builtins", handler: c_help },
];

/// Find a builtin by its name or any synonym.
pub fn lookup(name: &str) -> Option<&'static Builtin> {
    BUILTINS.iter().find(|b| b.name == name || b.aliases.contains(&name))
}

/// Dispatch a `huragok <rest>` line (game thread). Empty -> help; unknown -> error.
pub fn dispatch(pc: *mut u8, rest: &str) {
    let rest = rest.trim();
    let (name, args) = match rest.split_once(char::is_whitespace) {
        Some((n, a)) => (n, a.trim_start()),
        None => (rest, ""),
    };
    let name = if name.is_empty() { "help" } else { name };
    match lookup(name) {
        Some(b) => (b.handler)(pc, args),
        None => crate::rep!("[huragok] unknown builtin '{name}' (try: help)"),
    }
}

/// Curated `hs:` verbs (known-real, referenced across the mod/game) offered for Tab completion.
pub const HS_VERBS: &[&str] = &[
    "hs:ai_enable",
    "hs:ai_allegiance",
    "hs:ai_allegiance_remove",
    "hs:skull_enable",
    "hs:player_set_elite_loadout",
];

/// Completion candidates that start with `prefix`: `huragok <builtin>`, config aliases, then hs: verbs.
pub fn candidates(prefix: &str) -> Vec<String> {
    let mut out = Vec::new();
    for b in BUILTINS {
        let c = format!("huragok {}", b.name);
        if c.starts_with(prefix) {
            out.push(c);
        }
    }
    for a in crate::config::alias_names() {
        if a.starts_with(prefix) {
            out.push(a);
        }
    }
    for v in HS_VERBS {
        if v.starts_with(prefix) {
            out.push((*v).to_string());
        }
    }
    out
}

// ---- handlers (wrap the previous match arms verbatim) ----------------------------------------

fn first(args: &str) -> Option<&str> {
    args.split_whitespace().next()
}

fn c_possess(pc: *mut u8, _a: &str) {
    crate::possess::select_and_possess(pc);
}
fn c_control(pc: *mut u8, _a: &str) {
    crate::possess::control(pc);
}
fn c_release(_pc: *mut u8, _a: &str) {
    crate::possess::unpossess();
}
fn c_ai(pc: *mut u8, a: &str) {
    crate::possess::set_ai(pc, first(a) != Some("off"));
}
fn c_view(_pc: *mut u8, a: &str) {
    crate::possess::set_view(first(a).unwrap_or("toggle"));
}
fn c_diagunit(pc: *mut u8, _a: &str) {
    crate::possess::diagunit(pc);
}
fn c_diagweapon(pc: *mut u8, _a: &str) {
    crate::possess::diagweapon(pc);
}
fn c_dump(pc: *mut u8, _a: &str) {
    crate::dump::run(pc);
}
fn c_run(_pc: *mut u8, _a: &str) {
    crate::script::run_now();
}
fn c_diag(_pc: *mut u8, a: &str) {
    match first(a) {
        Some("on") => crate::config::set_show_diag(true),
        Some("off") => crate::config::set_show_diag(false),
        _ => {
            crate::config::toggle_diag();
        }
    }
    crate::rep!(
        "[console] diagnostics {}",
        if crate::config::show_diag() { "shown" } else { "hidden" }
    );
}
fn c_reload(_pc: *mut u8, _a: &str) {
    crate::config::request_reload();
    crate::rep!("[console] reloading huragok.ini...");
}
fn c_help(_pc: *mut u8, _a: &str) {
    crate::rep!("[huragok] builtins:");
    for b in BUILTINS {
        if b.aliases.is_empty() {
            crate::rep!(" {:<11} {}", b.name, b.help);
        } else {
            crate::rep!(" {:<11} {}  (aka {})", b.name, b.help, b.aliases.join(", "));
        }
    }
}
