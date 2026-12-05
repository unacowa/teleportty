//! The user's settings: `$XDG_CONFIG_HOME/teleportty/config.toml` (or the file
//! named by `TELEPORTTY_CONFIG`). Read once at start. Local to this machine,
//! never shared. A wrong entry is reported on stderr and skipped; the app
//! always starts.
//!
//! ```toml
//! [keys]                      # laid over the defaults
//! "ctrl+shift+d" = "new_split right"
//! "ctrl+shift+n" = "new_window"
//! "ctrl+tab"     = "none"     # take a default away
//!
//! [theme]                     # everything else is derived from these three
//! name = "Dracula"            # a theme file in Ghostty's format (see theme.rs); the three below win over it
//! background = "#0f1011"
//! foreground = "#ededef"
//! accent     = "#8fa6ff"
//! inactive_opacity = 0.7      # the panes of a split that are not the active one; 0.5 to 1.0 (1.0: not dimmed)
//!
//! [font]                      # the terminal's text
//! family = "Hack"
//! size   = 13
//!
//! [ui]
//! gpu = "sites"               # who renders with the GPU: "sites" (site panes only), "off" (nothing), "on" (everything)
//!
//! [ui.font]                   # the app's own text: tab bar, palette, pane labels, lists
//! family = "Noto Sans"
//! size   = 13                 # 10 to 24; heights and widths follow from it
//!
//! [terminal]                  # what a new session runs instead of the login shell
//! command = "zsh -l"          # or ["zsh", "-l"]
//!
//! [ssh]                       # panes on other machines
//! reconnect = false           # a lost connection waits for Enter instead of coming back by itself
//! keepalive = false           # pass no keep-alive / timeout options to ssh (~/.ssh/config decides)
//!
//! [attention]                 # what the programs in the panes report
//! program_status = false      # ignore OSC 7501 and OSC 9;4 (no status on panes and tabs)
//!
//! [update]                    # see update.rs
//! check = false               # never ask the release server for a newer version
//! ```

use std::collections::HashMap;
use std::path::PathBuf;

use serde::Deserialize;

use crate::theme::{self, Theme};

/// (key combo, action, argument). The first combo of an action is the one shown in the UI.
const DEFAULT_KEYS: &[(&str, &str, &str)] = &[
    ("ctrl+shift+KeyT", "new_tab", ""),
    ("ctrl+shift+KeyW", "close_tab", ""),
    ("ctrl+shift+KeyQ", "quit", ""),
    ("ctrl+alt+KeyW", "close_window", ""),
    ("ctrl+shift+KeyP", "palette", ""),
    ("ctrl+PageDown", "next_tab", ""),
    ("ctrl+Tab", "next_tab", ""),
    ("ctrl+shift+ArrowRight", "next_tab", ""),
    ("ctrl+PageUp", "previous_tab", ""),
    ("ctrl+shift+Tab", "previous_tab", ""),
    ("ctrl+shift+ArrowLeft", "previous_tab", ""),
    ("alt+Digit1", "goto_tab", "1"),
    ("alt+Digit2", "goto_tab", "2"),
    ("alt+Digit3", "goto_tab", "3"),
    ("alt+Digit4", "goto_tab", "4"),
    ("alt+Digit5", "goto_tab", "5"),
    ("alt+Digit6", "goto_tab", "6"),
    ("alt+Digit7", "goto_tab", "7"),
    ("alt+Digit8", "goto_tab", "8"),
    ("alt+Digit9", "last_tab", ""),
    ("ctrl+shift+KeyO", "new_split", "right"),
    ("ctrl+shift+KeyE", "new_split", "down"),
    ("ctrl+alt+ArrowLeft", "goto_split", "left"),
    ("ctrl+alt+ArrowRight", "goto_split", "right"),
    ("ctrl+alt+ArrowUp", "goto_split", "up"),
    ("ctrl+alt+ArrowDown", "goto_split", "down"),
    ("ctrl+shift+KeyA", "next_attention", ""),
];

type Rgb = (u8, u8, u8);
const BACKGROUND: Rgb = (0x0f, 0x10, 0x11);
const FOREGROUND: Rgb = (0xed, 0xed, 0xef);
const ACCENT: Rgb = (0x8f, 0xa6, 0xff);
/// The panes of a split that are not the active one are faded toward the
/// background by this much, and lose some of their colour.
const INACTIVE_OPACITY: f64 = 0.7;
const INACTIVE_SATURATION: f64 = 0.6;
/// palette colours 0..15 under the names xterm.js gives them
const ANSI: [&str; 16] = [
    "black", "red", "green", "yellow", "blue", "magenta", "cyan", "white",
    "brightBlack", "brightRed", "brightGreen", "brightYellow", "brightBlue", "brightMagenta", "brightCyan", "brightWhite",
];

/// The interface is laid out on a grid of `--u` (4px at the default size of
/// 13px); the unit follows the interface font size, in whole pixels.
const UI_SIZE: f64 = 13.0;
fn ui_unit(size: f64) -> f64 {
    (size * 4.0 / UI_SIZE).round()
}
/// tab bar height in units (`--bar-h` in ui/tokens.css is the same product)
const BAR_UNITS: f64 = 10.0;
pub const DEFAULT_BAR_H: f64 = 40.0;

/// Which webviews render with the GPU (`[ui] gpu`). An accelerated webview
/// keeps several buffers of its own size in GPU memory, also while hidden.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Gpu {
    /// site panes only; the app's own pages are drawn in software
    Sites,
    /// no webview
    Off,
    /// every webview (WebKitGTK's default)
    On,
}

pub struct Config {
    pub keys: Vec<(String, String, String)>,
    /// colour of the hairline between panes (the window background)
    pub hairline: Rgb,
    /// run in each of the app's own pages before anything else: sets the
    /// colours, the interface font and `window.__TELEPORTTY = {theme, keys}`
    pub init_script: String,
    /// height of the tab bar (px), from the interface font size
    pub bar_h: f64,
    /// what a new session runs (empty: zmx's default, a login $SHELL)
    pub command: Vec<String>,
    /// look for a newer version (at start, then daily)
    pub update_check: bool,
    /// a pane on another machine whose connection was lost connects again by itself
    pub ssh_reconnect: bool,
    /// ssh gets our keep-alive and timeout options (a dead link is noticed in seconds)
    pub ssh_keepalive: bool,
    /// keep and show what the programs in the panes report (OSC 7501, OSC 9;4)
    pub program_status: bool,
    /// which webviews render with the GPU
    pub gpu: Gpu,
}

#[derive(Deserialize, Default)]
struct File {
    #[serde(default)]
    keys: HashMap<String, String>,
    #[serde(default)]
    theme: HashMap<String, toml::Value>,
    #[serde(default)]
    font: HashMap<String, toml::Value>,
    #[serde(default)]
    ui: HashMap<String, toml::Value>,
    #[serde(default)]
    terminal: HashMap<String, toml::Value>,
    #[serde(default)]
    ssh: HashMap<String, toml::Value>,
    #[serde(default)]
    attention: HashMap<String, toml::Value>,
    #[serde(default)]
    update: HashMap<String, toml::Value>,
}

/// The directory of the config file; None when `TELEPORTTY_CONFIG` names the file.
pub fn default_dir() -> Option<PathBuf> {
    if std::env::var_os("TELEPORTTY_CONFIG").is_some() {
        return None;
    }
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".config"));
    Some(base.join("teleportty"))
}

fn path() -> PathBuf {
    match (std::env::var_os("TELEPORTTY_CONFIG"), default_dir()) {
        (Some(p), _) => p.into(),
        (None, dir) => dir.unwrap_or_default().join("config.toml"),
    }
}

/// "Ctrl+Shift+p" -> "ctrl+shift+KeyP" (the form the key handler produces).
fn parse_combo(text: &str) -> Option<String> {
    let (mut ctrl, mut alt, mut shift) = (false, false, false);
    let mut key = None;
    for part in text.split('+').map(|p| p.trim().to_ascii_lowercase()) {
        match part.as_str() {
            "ctrl" | "control" => ctrl = true,
            "alt" => alt = true,
            "shift" => shift = true,
            _ if key.is_some() => return None,
            k => key = Some(k.to_string()),
        }
    }
    let key = key?;
    let name = match key.as_str() {
        "pagedown" | "page_down" | "pgdn" => "PageDown".to_string(),
        "pageup" | "page_up" | "pgup" => "PageUp".to_string(),
        "tab" => "Tab".to_string(),
        "left" | "arrowleft" => "ArrowLeft".to_string(),
        "right" | "arrowright" => "ArrowRight".to_string(),
        "up" | "arrowup" => "ArrowUp".to_string(),
        "down" | "arrowdown" => "ArrowDown".to_string(),
        k if k.len() == 1 && k.as_bytes()[0].is_ascii_alphabetic() => format!("Key{}", k.to_ascii_uppercase()),
        k if k.len() == 1 && k.as_bytes()[0].is_ascii_digit() => format!("Digit{k}"),
        k if k.len() >= 2 && k.starts_with('f') && matches!(k[1..].parse::<u8>(), Ok(1..=12)) => k.to_ascii_uppercase(),
        _ => return None,
    };
    // a bare letter or digit would take typing away from the terminal
    if !ctrl && !alt && !name.starts_with('F') {
        return None;
    }
    let mods: String =
        [(ctrl, "ctrl+"), (alt, "alt+"), (shift, "shift+")].iter().filter(|m| m.0).map(|m| m.1).collect();
    Some(mods + &name)
}

/// "new_split right" -> ("new_split", "right"), checked.
fn parse_action(text: &str) -> Option<(String, String)> {
    let mut words = text.split_whitespace();
    let name = words.next()?;
    let arg = words.next().unwrap_or("");
    if words.next().is_some() {
        return None;
    }
    let ok = match name {
        "new_tab" | "close_tab" | "quit" | "palette" | "dashboard" | "next_tab" | "previous_tab" | "last_tab"
        | "reconnect" | "next_attention" | "close_window" | "open_window" | "new_window" | "rename_window" | "delete_window" => arg.is_empty(),
        // to a window picked in the palette, or straight to a new one
        "move_tab" => matches!(arg, "" | "new"),
        "new_split" => matches!(arg, "right" | "down"),
        "goto_split" => matches!(arg, "left" | "right" | "up" | "down"),
        "goto_tab" => matches!(arg.parse::<u32>(), Ok(1..)),
        _ => false,
    };
    ok.then(|| (name.to_string(), arg.to_string()))
}

fn parse_color(text: &str) -> Option<Rgb> {
    let hex = text.trim().strip_prefix('#')?;
    let hex: String = match hex.len() {
        3 => hex.chars().flat_map(|c| [c, c]).collect(),
        6 => hex.to_string(),
        _ => return None,
    };
    let n = u32::from_str_radix(&hex, 16).ok()?;
    Some(((n >> 16) as u8, (n >> 8) as u8, n as u8))
}

/// `a` moved `t` of the way to `b`.
fn mix(a: Rgb, b: Rgb, t: f64) -> Rgb {
    let f = |x: u8, y: u8| (x as f64 + (y as f64 - x as f64) * t).round() as u8;
    (f(a.0, b.0), f(a.1, b.1), f(a.2, b.2))
}

fn hex(c: Rgb) -> String {
    format!("#{:02x}{:02x}{:02x}", c.0, c.1, c.2)
}

/// How a combo is shown: "ctrl+shift+KeyP" -> "Ctrl Shift P".
fn show(combo: &str) -> String {
    combo
        .split('+')
        .map(|p| match p {
            "ctrl" => "Ctrl".to_string(),
            "alt" => "Alt".to_string(),
            "shift" => "Shift".to_string(),
            "PageDown" => "PgDn".to_string(),
            "PageUp" => "PgUp".to_string(),
            "ArrowLeft" => "←".to_string(),
            "ArrowRight" => "→".to_string(),
            "ArrowUp" => "↑".to_string(),
            "ArrowDown" => "↓".to_string(),
            k => k.trim_start_matches("Key").trim_start_matches("Digit").to_string(),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn load() -> Config {
    let path = path();
    let warn = |what: String| eprintln!("teleportty: {}: {what}", path.display());
    let file: File = match std::fs::read_to_string(&path) {
        Ok(text) => toml::from_str(&text).unwrap_or_else(|e| {
            warn(format!("cannot be read; running with the defaults\n{e}"));
            File::default()
        }),
        Err(_) => File::default(), // no file: defaults
    };

    let mut keys: Vec<(String, String, String)> =
        DEFAULT_KEYS.iter().map(|(k, n, a)| (k.to_string(), n.to_string(), a.to_string())).collect();
    let mut entries: Vec<_> = file.keys.iter().collect();
    entries.sort(); // HashMap order is random; keep the result stable
    for (combo_text, action_text) in entries {
        let Some(combo) = parse_combo(combo_text) else {
            warn(format!("[keys] \"{combo_text}\" is not a key (ignored)"));
            continue;
        };
        if action_text.trim() == "none" {
            keys.retain(|k| k.0 != combo);
            continue;
        }
        let Some((name, arg)) = parse_action(action_text) else {
            warn(format!("[keys] \"{combo_text}\": \"{action_text}\" is not a known action (ignored)"));
            continue;
        };
        keys.retain(|k| k.0 != combo);
        // the user's choice is the one to show for this action
        keys.insert(0, (combo, name, arg));
    }

    // built-in colours < the theme file ([theme] name) < background / foreground / accent
    let named = match file.theme.get("name") {
        None => Theme::default(),
        Some(toml::Value::String(name)) => match theme::load(name) {
            Ok((theme, from, bad)) => {
                if !bad.is_empty() {
                    let lines: Vec<String> = bad.iter().map(|n| n.to_string()).collect();
                    eprintln!(
                        "teleportty: {}: not a colour on line {} (write #rrggbb; skipped)",
                        from.display(),
                        lines.join(", ")
                    );
                }
                theme
            }
            Err(why) => {
                warn(format!("[theme] name = \"{name}\": {why}; using the default colours"));
                Theme::default()
            }
        },
        Some(value) => {
            warn(format!("[theme] name = {value} is not usable (write \"Theme Name\"; using the default colours)"));
            Theme::default()
        }
    };
    let color = |name: &str, default: Rgb| match file.theme.get(name) {
        None => default,
        Some(value) => value.as_str().and_then(parse_color).unwrap_or_else(|| {
            warn(format!("[theme] {name} = {value} is not a colour (write \"#rrggbb\"; using the default)"));
            default
        }),
    };
    let bg = color("background", named.background.unwrap_or(BACKGROUND));
    let fg = color("foreground", named.foreground.unwrap_or(FOREGROUND));
    let accent = color("accent", named.accent(bg).unwrap_or(ACCENT));
    let inactive_opacity = match file.theme.get("inactive_opacity") {
        None => INACTIVE_OPACITY,
        Some(v) => match v.as_float().or(v.as_integer().map(|i| i as f64)) {
            Some(n) if (0.5..=1.0).contains(&n) => n,
            _ => {
                warn(format!(
                    "[theme] inactive_opacity = {v} is not usable (a number from 0.5 to 1.0; using the default)"
                ));
                INACTIVE_OPACITY
            }
        },
    };
    for name in file.theme.keys() {
        if !matches!(name.as_str(), "name" | "background" | "foreground" | "accent" | "inactive_opacity") {
            warn(format!("[theme] {name} is not a known entry (ignored)"));
        }
    }

    // the terminal's font; "monospace" always stays as the fallback
    let mut family = "monospace".to_string();
    let mut size = 13.0;
    for (name, value) in &file.font {
        match (name.as_str(), value) {
            ("family", toml::Value::String(f)) if !f.trim().is_empty() => family = format!("{}, monospace", f.trim()),
            ("size", v) => match v.as_float().or(v.as_integer().map(|i| i as f64)) {
                Some(n) if (6.0..=72.0).contains(&n) => size = n,
                _ => warn(format!("[font] size = {v} is not usable (a number from 6 to 72; using the default)")),
            },
            ("family", v) => warn(format!("[font] family = {v} is not usable (write \"Font Name\"; using the default)")),
            _ => warn(format!("[font] {name} is not a known entry (ignored)")),
        }
    }

    // the interface's font ([ui.font]), apart from the terminal's; the
    // built-in families always stay as the fallback
    let mut ui_family: Option<String> = None;
    let mut ui_size = UI_SIZE;
    let mut gpu = Gpu::Sites;
    for (name, value) in &file.ui {
        if name == "gpu" {
            match value.as_str() {
                Some("sites") => gpu = Gpu::Sites,
                Some("off") => gpu = Gpu::Off,
                Some("on") => gpu = Gpu::On,
                _ => warn(format!(
                    "[ui] gpu = {value} is not usable (write \"sites\", \"off\" or \"on\"; using the default)"
                )),
            }
            continue;
        }
        let toml::Value::Table(font) = value else {
            warn(format!("[ui] {name} is not a known entry (ignored)"));
            continue;
        };
        if name != "font" {
            warn(format!("[ui.{name}] is not a known section (ignored)"));
            continue;
        }
        for (name, value) in font {
            match (name.as_str(), value) {
                ("family", toml::Value::String(f)) if !f.trim().is_empty() => ui_family = Some(f.trim().to_string()),
                ("size", v) => match v.as_float().or(v.as_integer().map(|i| i as f64)) {
                    Some(n) if (10.0..=24.0).contains(&n) => ui_size = n,
                    _ => warn(format!("[ui.font] size = {v} is not usable (a number from 10 to 24; using the default)")),
                },
                ("family", v) => {
                    warn(format!("[ui.font] family = {v} is not usable (write \"Font Name\"; using the default)"))
                }
                _ => warn(format!("[ui.font] {name} is not a known entry (ignored)")),
            }
        }
    }
    let unit = ui_unit(ui_size);

    // the command of a new session: a string (split at spaces) or a list
    let mut command: Vec<String> = Vec::new();
    for (name, value) in &file.terminal {
        match (name.as_str(), value) {
            ("command", toml::Value::String(text)) => command = text.split_whitespace().map(String::from).collect(),
            ("command", toml::Value::Array(items)) if items.iter().all(|i| i.is_str()) => {
                command = items.iter().filter_map(|i| i.as_str()).map(String::from).collect()
            }
            ("command", v) => warn(format!("[terminal] command = {v} is not usable (write \"zsh -l\" or [\"zsh\", \"-l\"]; ignored)")),
            _ => warn(format!("[terminal] {name} is not a known entry (ignored)")),
        }
    }
    if command.first().is_some_and(|c| c.is_empty() || c.starts_with('-')) {
        warn("[terminal] command does not start with a command name (ignored)".to_string());
        command.clear();
    }

    let (mut ssh_reconnect, mut ssh_keepalive) = (true, true);
    for (name, value) in &file.ssh {
        match (name.as_str(), value) {
            ("reconnect", toml::Value::Boolean(on)) => ssh_reconnect = *on,
            ("keepalive", toml::Value::Boolean(on)) => ssh_keepalive = *on,
            ("reconnect" | "keepalive", v) => {
                warn(format!("[ssh] {name} = {v} is not usable (write true or false; using the default)"))
            }
            _ => warn(format!("[ssh] {name} is not a known entry (ignored)")),
        }
    }

    let mut program_status = true;
    for (name, value) in &file.attention {
        match (name.as_str(), value) {
            ("program_status", toml::Value::Boolean(on)) => program_status = *on,
            ("program_status", v) => {
                warn(format!("[attention] program_status = {v} is not usable (write true or false; using the default)"))
            }
            _ => warn(format!("[attention] {name} is not a known entry (ignored)")),
        }
    }

    let mut update_check = true;
    for (name, value) in &file.update {
        match (name.as_str(), value) {
            ("check", toml::Value::Boolean(on)) => update_check = *on,
            ("check", v) => warn(format!("[update] check = {v} is not usable (write true or false; using the default)")),
            _ => warn(format!("[update] {name} is not a known entry (ignored)")),
        }
    }

    // surfaces step from the background toward the text colour, so the same
    // rule gives a dark or a light theme
    let luma = |c: Rgb| 0.2126 * c.0 as f64 + 0.7152 * c.1 as f64 + 0.0722 * c.2 as f64;
    let mut css = vec![
        ("--bg0", hex(bg)),
        ("--bg1", hex(mix(bg, fg, 0.03))),
        ("--bg2", hex(mix(bg, fg, 0.06))),
        ("--bg3", hex(mix(bg, fg, 0.10))),
        ("--line", format!("rgba({},{},{},.10)", fg.0, fg.1, fg.2)),
        ("--text1", hex(fg)),
        ("--text2", hex(mix(fg, bg, 0.33))),
        ("--text3", hex(mix(fg, bg, 0.43))),
        ("--accent", hex(accent)),
        ("color-scheme", if luma(bg) < luma(fg) { "dark" } else { "light" }.to_string()),
        // the type scale and every height in ui/tokens.css follow from these two
        ("--fs", format!("{ui_size}px")),
        ("--u", format!("{unit}px")),
        // the inactive panes of a split (1.0: left as they are, colour included)
        ("--inactive-opacity", format!("{inactive_opacity}")),
        (
            "--inactive-filter",
            if inactive_opacity < 1.0 { format!("saturate({INACTIVE_SATURATION})") } else { "none".to_string() },
        ),
    ];
    if let Some(f) = &ui_family {
        // a CSS string: backslash and quote escaped; put before the built-in families
        let quoted = f.replace('\\', "\\\\").replace('"', "\\\"").replace(char::is_control, "");
        css.push(("--ui", format!("\"{quoted}\", var(--ui-base)")));
    }
    let mut shown: HashMap<String, String> = HashMap::new();
    for (combo, name, arg) in &keys {
        let action = if arg.is_empty() { name.clone() } else { format!("{name} {arg}") };
        shown.entry(action).or_insert_with(|| show(combo));
    }
    // the terminal's colours (xterm.js ITheme). What a theme does not give
    // stays as it is without one: the cursor in the text colour, the selection
    // mixed from the accent, xterm.js's own 16 colours.
    let mut term = serde_json::Map::new();
    let mut set = |key: &str, c: Rgb| term.insert(key.to_string(), hex(c).into());
    set("background", bg);
    set("foreground", fg);
    set("cursor", named.cursor.unwrap_or(fg));
    set("cursorAccent", named.cursor_text.unwrap_or(bg));
    set("selectionBackground", named.selection_background.unwrap_or(mix(bg, accent, 0.35)));
    if let Some(c) = named.selection_foreground {
        set("selectionForeground", c);
    }
    for (name, c) in ANSI.iter().zip(named.palette) {
        if let Some(c) = c {
            set(name, c);
        }
    }
    let data = serde_json::json!({
        "css": css.iter().map(|(k, v)| (k.to_string(), v.clone())).collect::<HashMap<_, _>>(),
        "theme": term,
        "font": { "family": family, "size": size },
        "keys": shown,
        "program_status": program_status,
    });
    let init_script = format!(
        "(() => {{ const d = {data}; window.__TELEPORTTY = d; \
         const apply = () => {{ const s = document.documentElement.style; \
         for (const k in d.css) s.setProperty(k, d.css[k]); }}; \
         if (document.documentElement) apply(); else document.addEventListener('readystatechange', apply, {{ once: true }}); }})();"
    );
    Config {
        keys,
        hairline: mix(bg, fg, 0.12),
        init_script,
        bar_h: BAR_UNITS * unit,
        command,
        update_check,
        ssh_reconnect,
        ssh_keepalive,
        program_status,
        gpu,
    }
}
