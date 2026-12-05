//! teleportty: workspace > windows > tabs > splits > one webview per pane.
//!
//! One OS window per open window of the workspace (labels `w<N>`), each with
//! its own chrome and its panes as child webviews:
//!
//!   frame-<N>       the tab bar (top strip) of OS window N
//!   palette-<N>     its launcher overlay
//!   chooser-<N>     the window list, while that OS window shows no window yet
//!   term-<id>       a terminal pane: xterm.js attached to `zmx attach <session>`
//!   site-<id>       an arbitrary site (no access to the Rust side)
//!   dash-<id>       the session list page
//!
//! A workspace has a UUID and holds several named windows. What is shared
//! about it (name, hosts, the windows with their tabs and splits) is saved on
//! every change to $XDG_STATE_HOME/teleportty/v2/workspaces/<UUID>.json; what
//! belongs to this machine only (which windows are open here, their current
//! tab, size, when they were last used) to .../v2/local/<UUID>.json.
//! Directory override: TELEPORTTY_STATE_DIR. A shared workspace is also kept
//! on Nostr relays (see share.rs) and can be opened on another machine by
//! its UUID.
//!
//!   teleportty                 the window list of the workspace used last
//!   teleportty --window NAME   open that window, skipping the list
//!   teleportty --new           start a new workspace
//!   teleportty --share         share the workspace used last; prints its UUID
//!   teleportty --open UUID     open a shared workspace by UUID
//!   teleportty --list          list the workspaces on this machine and their windows
//!   teleportty --version       print the version
//!
//! (`--restore`, used by the restart after an update: open the windows that
//! were open instead of the list.)

mod config;
mod share;
mod status;
mod theme;
mod update;

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use portable_pty::{native_pty_system, ChildKiller, CommandBuilder, MasterPty, PtySize};
use serde::{Deserialize, Serialize};
use tauri::ipc::{Channel, InvokeResponseBody};
use tauri::webview::WebviewBuilder;
use tauri::window::WindowBuilder;
use tauri::{
    AppHandle, Emitter, LogicalPosition, LogicalSize, Manager, State, Webview, WebviewUrl,
    WindowEvent,
};

/// height of the tab bar: follows the interface font size (config.rs), set once at start
static BAR_H: std::sync::OnceLock<f64> = std::sync::OnceLock::new();
fn bar_h() -> f64 {
    *BAR_H.get().unwrap_or(&config::DEFAULT_BAR_H)
}
/// hairline between panes (the window background shows through)
const GAP: f64 = 1.0;
const SESSION_PREFIX: &str = "teleportty";
/// version of the workspace file and of what goes to the relays
const FORMAT: u32 = 2;
/// size of an OS window that has none remembered
const DEFAULT_SIZE: (f64, f64) = (1280.0, 720.0);

// ---------------------------------------------------------------- model

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Dir {
    /// children side by side
    Horizontal,
    /// children stacked
    Vertical,
}

#[derive(Serialize, Deserialize, Clone, PartialEq)]
#[serde(tag = "type", rename_all = "lowercase")]
enum Pane {
    Terminal { host: String, session: String },
    Site { url: String },
    /// the built-in page that picks what to open; replaced by the choice
    Dashboard,
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(untagged)]
enum Node {
    Split { split: Dir, ratio: f64, children: Vec<Node> },
    Leaf {
        pane: Pane,
        #[serde(skip)]
        id: u32,
    },
}

#[derive(Clone, Copy)]
struct Rect {
    x: f64,
    y: f64,
    w: f64,
    h: f64,
}

impl Node {
    fn leaves(&self, out: &mut Vec<(u32, Pane)>) {
        match self {
            Node::Leaf { pane, id } => out.push((*id, pane.clone())),
            Node::Split { children, .. } => children.iter().for_each(|c| c.leaves(out)),
        }
    }

    fn rects(&self, r: Rect, out: &mut Vec<(u32, Rect)>) {
        match self {
            Node::Leaf { id, .. } => out.push((*id, r)),
            Node::Split { split, ratio, children } if children.len() == 2 => {
                let ratio = ratio.clamp(0.05, 0.95);
                let (a, b) = match split {
                    Dir::Horizontal => {
                        let w = ((r.w - GAP) * ratio).floor();
                        (Rect { w, ..r }, Rect { x: r.x + w + GAP, w: r.w - w - GAP, ..r })
                    }
                    Dir::Vertical => {
                        let h = ((r.h - GAP) * ratio).floor();
                        (Rect { h, ..r }, Rect { y: r.y + h + GAP, h: r.h - h - GAP, ..r })
                    }
                };
                children[0].rects(a, out);
                children[1].rects(b, out);
            }
            Node::Split { children, .. } => children.iter().for_each(|c| c.rects(r, out)),
        }
    }

    fn assign_ids(&mut self, next: &mut u32) {
        match self {
            Node::Leaf { id, .. } => {
                *id = *next;
                *next += 1;
            }
            Node::Split { children, .. } => children.iter_mut().for_each(|c| c.assign_ids(next)),
        }
    }

    /// Give each leaf the id of an equal pane in `old` (taking it out of
    /// `old`), else a new id: panes that stay keep their webview.
    fn adopt_ids(&mut self, old: &mut Vec<(u32, Pane)>, next: &mut u32) {
        match self {
            Node::Leaf { id, pane } => match old.iter().position(|(_, p)| p == pane) {
                Some(i) => *id = old.remove(i).0,
                None => {
                    *id = *next;
                    *next += 1;
                }
            },
            Node::Split { children, .. } => {
                children.iter_mut().for_each(|c| c.adopt_ids(old, next))
            }
        }
    }

    /// Turn leaf `target` into another pane (with a new id: its webview changes).
    fn replace(&mut self, target: u32, new: &Pane, new_id: u32) -> bool {
        match self {
            Node::Leaf { id, pane } if *id == target => {
                *pane = new.clone();
                *id = new_id;
                true
            }
            Node::Leaf { .. } => false,
            Node::Split { children, .. } => {
                children.iter_mut().any(|c| c.replace(target, new, new_id))
            }
        }
    }

    /// Replace leaf `target` by a split holding it and `new`.
    fn split(&mut self, target: u32, dir: Dir, new: &Node) -> bool {
        match self {
            Node::Leaf { id, .. } if *id == target => {
                let old = self.clone();
                *self = Node::Split { split: dir, ratio: 0.5, children: vec![old, new.clone()] };
                true
            }
            Node::Leaf { .. } => false,
            Node::Split { children, .. } => children.iter_mut().any(|c| c.split(target, dir, new)),
        }
    }

    /// Remove leaf `target`; a split left with one child collapses into it.
    fn remove(self, target: u32) -> Option<Node> {
        match self {
            Node::Leaf { id, .. } if id == target => None,
            Node::Leaf { .. } => Some(self),
            Node::Split { split, ratio, children } => {
                let mut kept: Vec<Node> =
                    children.into_iter().filter_map(|c| c.remove(target)).collect();
                match kept.len() {
                    0 => None,
                    1 => kept.pop(),
                    _ => Some(Node::Split { split, ratio, children: kept }),
                }
            }
        }
    }

    fn first_leaf(&self) -> u32 {
        match self {
            Node::Leaf { id, .. } => *id,
            Node::Split { children, .. } => children.first().map_or(0, Node::first_leaf),
        }
    }

    fn find(&self, target: u32) -> Option<&Pane> {
        match self {
            Node::Leaf { id, pane } => (*id == target).then_some(pane),
            Node::Split { children, .. } => children.iter().find_map(|c| c.find(target)),
        }
    }
}

#[derive(Serialize, Deserialize, Clone)]
struct Tab {
    layout: Node,
    #[serde(skip)]
    focus: u32,
}

/// One window of the workspace: everything in here is shared.
#[derive(Serialize, Deserialize, Clone)]
struct Win {
    /// stable, random; names may repeat, ids do not
    id: String,
    name: String,
    /// bumped on every change to this window; the higher one wins
    #[serde(default)]
    revision: u64,
    /// unix time of that change; breaks ties between equal revisions
    #[serde(default)]
    updated_at: u64,
    tabs: Vec<Tab>,
}

/// The shared part of a workspace: the workspace file, and (cut into one
/// index and one event per window) what goes to the relays.
#[derive(Serialize, Deserialize, Clone)]
struct Workspace {
    version: u32,
    name: String,
    /// revision / time of the index: name, hosts, order of the windows
    #[serde(default)]
    revision: u64,
    #[serde(default)]
    updated_at: u64,
    /// other machines this workspace has been used with (offered in the palette)
    #[serde(default)]
    hosts: Vec<String>,
    windows: Vec<Win>,
    /// windows that were deleted: id -> unix time. A deletion is final: a
    /// copy of such a window that comes from a relay is not taken back.
    #[serde(default)]
    deleted: BTreeMap<String, u64>,
}

/// What this machine remembers about one window (never shared).
#[derive(Serialize, Deserialize, Clone, Default)]
struct LocalWin {
    /// open in the running teleportty (as of the last save)
    #[serde(default)]
    open: bool,
    #[serde(default)]
    current_tab: usize,
    /// per tab: which pane has the focus (its position among the tab's panes)
    #[serde(default)]
    focus: Vec<usize>,
    /// unix time it was last opened or closed here; 0: never
    #[serde(default)]
    last_used: u64,
    /// last size of its OS window (logical pixels)
    #[serde(default)]
    size: Option<(f64, f64)>,
}

/// The local file of a workspace: this machine's view of it (never shared).
#[derive(Serialize, Deserialize, Clone, Default)]
struct Local {
    /// kept on the relays too
    #[serde(default)]
    shared: bool,
    #[serde(default)]
    windows: BTreeMap<String, LocalWin>,
}

struct PtyHandle {
    writer: Box<dyn Write + Send>,
    master: Box<dyn MasterPty + Send>,
    killer: Box<dyn ChildKiller + Send + Sync>,
    /// which start of the pane's command this is (a pane may be started again
    /// while the thread of an earlier start is still winding down)
    serial: u64,
    /// the output side: the page's channel and what it has not processed yet
    out: Out,
}

/// Where the connection of a pane on another machine stands.
#[derive(Clone, Copy, PartialEq)]
enum LinkState {
    /// no ssh is running; the next attempt starts at `Link::due`
    Waiting,
    /// ssh is running and has shown nothing yet
    Connecting,
    Up,
}

/// The connection of a terminal pane on another machine (see "links" below).
/// It outlives the single ssh runs: a lost connection is made again.
struct Link {
    host: String,
    /// the page's channel for output; one for all the attempts
    out: Out,
    cols: u16,
    rows: u16,
    state: LinkState,
    /// attempts that failed in a row
    failures: u32,
    due: Instant,
    /// since when it is up
    since: Instant,
    /// it has been up at least once (the pane shows a screen worth keeping)
    was_up: bool,
    /// the last thing ssh said when an attempt failed
    reason: String,
}

/// An OS window of this process.
struct OsWin {
    /// the window of the workspace it shows; None: the window list
    win: Option<String>,
    /// its palette (launcher overlay) is showing
    palette: bool,
}

struct Inner {
    uuid: String,
    ws: Workspace,
    local: Local,
    /// the OS windows that should exist, by label (`w<N>`); `sync` makes it so
    os: BTreeMap<String, OsWin>,
    next_os: u32,
    /// pane ids are unique in the process, whatever window the pane is in
    next_id: u32,
    ptys: HashMap<u32, PtyHandle>,
    next_serial: u64,
    /// the connections of the terminal panes on other machines that are in an open window
    links: HashMap<u32, Link>,
    /// per host: no attempt starts before this (they are spread out)
    host_gate: HashMap<String, Instant>,
    /// working directory for panes that have not started yet
    cwd: HashMap<u32, String>,
    /// panes that rang the bell or sent a notification while their tab was not showing
    marks: HashSet<u32>,
    /// titles set by the programs in the panes (OSC 0 / 2); not saved
    titles: HashMap<u32, String>,
    /// what the programs in the panes say about themselves (status.rs); not saved, not shared
    status: HashMap<u32, status::Records>,
    /// per pane: when a status last went to the desktop as a notification
    notified: HashMap<u32, Instant>,
    /// where "go to the next pane that needs you" went last
    last_need: Option<status::Need>,
    /// one line for the window list (e.g. `--window NAME` found nothing)
    note: String,
    /// something changed since the files were written
    unsaved: bool,
    /// changed here and not yet sent to the relays: the index, windows (by id;
    /// an id that is in `ws.deleted` stands for its deletion)
    index_dirty: bool,
    dirty: HashSet<String>,
}

struct Shared(Mutex<Inner>);

/// Wakes the sharing task after a local change.
struct ShareTx(tokio::sync::mpsc::UnboundedSender<()>);

/// Which OS windows a `sync` gives the keyboard focus back to (their focused pane).
#[derive(Clone, Copy)]
enum Focus<'a> {
    No,
    Os(&'a str),
    All,
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

// ---------------------------------------------------------------- helpers

fn local_host() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|s| s.trim().to_string())
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| std::env::var("HOSTNAME").ok())
        .unwrap_or_else(|| "localhost".into())
}

fn state_dir() -> PathBuf {
    if let Some(p) = std::env::var_os("TELEPORTTY_STATE_DIR") {
        return p.into();
    }
    let base = std::env::var_os("XDG_STATE_HOME").map(PathBuf::from).unwrap_or_else(|| {
        PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".local/state")
    });
    base.join("teleportty")
}

/// The name this program had before; its directories are copied once.
const OLD_NAME: &str = "deskmux";

fn copy_tree(from: &std::path::Path, to: &std::path::Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let (src, dest) = (entry.path(), to.join(entry.file_name()));
        let kind = std::fs::metadata(&src)?.file_type(); // follows symlinks
        if kind.is_dir() {
            copy_tree(&src, &dest)?;
        } else if kind.is_file() {
            std::fs::copy(&src, &dest)?;
        }
    }
    Ok(())
}

/// First start under the new name: copy the directory `deskmux` next to
/// `new` (if there is one, and `new` does not exist yet) to `new`. The old
/// directory is left as it is.
fn migrate_dir(new: &std::path::Path) {
    let old = new.with_file_name(OLD_NAME);
    if new.symlink_metadata().is_ok() || !old.is_dir() {
        return;
    }
    // copy under another name first, so that a copy that stops half way is
    // not taken for the finished one
    let tmp = new.with_file_name(format!("teleportty.migrating-{}", std::process::id()));
    match copy_tree(&old, &tmp).and_then(|_| std::fs::rename(&tmp, new)) {
        Ok(()) => eprintln!("teleportty: copied {} to {}", old.display(), new.display()),
        Err(e) => {
            let _ = std::fs::remove_dir_all(&tmp);
            eprintln!("teleportty: could not copy {} to {}: {e}", old.display(), new.display());
        }
    }
}

/// The state and config directories of the former name, unless the
/// directory (or the config file) is named by the environment.
fn migrate_old_name() {
    if std::env::var_os("TELEPORTTY_STATE_DIR").is_none() {
        migrate_dir(&state_dir());
    }
    if let Some(dir) = config::default_dir() {
        migrate_dir(&dir);
    }
}


/// Everything of the current format lives below this directory. Files of
/// the former format (`workspaces/`, `current` next to it) are left alone.
fn data_dir() -> PathBuf {
    state_dir().join(format!("v{FORMAT}"))
}

fn ws_path(uuid: &str) -> PathBuf {
    data_dir().join("workspaces").join(format!("{uuid}.json"))
}

fn local_path(uuid: &str) -> PathBuf {
    data_dir().join("local").join(format!("{uuid}.json"))
}

fn write_file(path: &std::path::Path, text: &str) {
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let tmp = path.with_extension("tmp");
    if std::fs::write(&tmp, text).is_ok() {
        let _ = std::fs::rename(&tmp, path);
    }
}

fn read_ws(uuid: &str) -> Option<Workspace> {
    let text = std::fs::read_to_string(ws_path(uuid)).ok()?;
    let ws: Workspace = serde_json::from_str(&text).ok()?;
    (ws.version == FORMAT).then_some(ws)
}

fn read_local(uuid: &str) -> Local {
    std::fs::read_to_string(local_path(uuid))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

/// UUID of the workspace used last.
fn last_uuid() -> Option<String> {
    let uuid = std::fs::read_to_string(data_dir().join("current")).ok()?.trim().to_string();
    uuid::Uuid::parse_str(&uuid).ok().map(|u| u.to_string())
}

/// A new window id: random, short, safe in a d-tag.
fn new_win_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..16].to_string()
}

/// A window id we are willing to take from a relay.
fn win_id_ok(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.chars().all(|c| c.is_ascii_alphanumeric())
}

/// A name as typed (or as it came from a relay): one line, not endless.
fn clean_name(name: &str) -> String {
    name.chars().filter(|c| !c.is_control()).take(80).collect::<String>().trim().to_string()
}

/// Quote for the remote shell.
fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// The command line for another machine's shell that runs `script` the way
/// a terminal there would: through a login shell, with the usual per-user
/// bin directories (a plain ssh command gets neither, and zmx often lives
/// in ~/.local/bin).
fn remote_cmd(script: &str) -> String {
    format!(
        "PATH=\"$PATH:$HOME/.local/bin:$HOME/bin\"; exec \"${{SHELL:-sh}}\" -lc {}",
        sh_quote(script)
    )
}

/// `[ssh]` of the config: (reconnect, keepalive); set once at start.
static SSH: std::sync::OnceLock<(bool, bool)> = std::sync::OnceLock::new();
fn ssh_reconnect() -> bool {
    SSH.get().is_none_or(|s| s.0)
}
fn ssh_keepalive() -> bool {
    SSH.get().is_none_or(|s| s.1)
}

/// The options every ssh of ours gets so that a dead link is noticed in
/// about ten seconds; none with `[ssh] keepalive = false` (the user's ssh
/// configuration decides then).
fn keepalive_opts(on: bool) -> &'static [&'static str] {
    if on {
        &["-o", "ServerAliveInterval=5", "-o", "ServerAliveCountMax=2"]
    } else {
        &[]
    }
}

/// The options of a pane's ssh.
fn pane_ssh_opts(keepalive: bool) -> Vec<&'static str> {
    let mut out = vec!["-t"];
    if keepalive {
        out.extend(["-o", "ConnectTimeout=10"]);
        out.extend(keepalive_opts(true));
    }
    out
}

/// The options of the short ssh calls (list or end sessions): they never
/// ask anything and never wait long, since the interface waits for them.
fn call_ssh_opts(keepalive: bool) -> Vec<&'static str> {
    let mut out = vec!["-o", "BatchMode=yes", "-o", "ConnectTimeout=5"];
    out.extend(keepalive_opts(keepalive));
    out
}

/// A host name we are willing to hand to ssh (it comes from a shared
/// workspace: never let it be read as an option).
fn host_ok(host: &str) -> bool {
    !host.is_empty()
        && !host.starts_with('-')
        && host.chars().all(|c| c.is_ascii_alphanumeric() || "-_.@:[]%".contains(c))
}

/// The zmx label teleportty keeps on a session: unix time of its last attach
/// from a teleportty pane (zmx itself only knows when it was created).
const ACCESS_LABEL: &str = "teleportty_access";
/// The same label under the program's former name: read (never written) for
/// sessions that have not been attached since the rename.
const OLD_ACCESS_LABEL: &str = "deskmux_access";

#[derive(Clone, Default, Serialize)]
struct Session {
    cwd: String,
    created: u64,
    /// 0: never opened from teleportty
    access: u64,
    clients: u32,
}

/// zmx sessions on `host` (this machine, or another one over ssh): name -> details.
/// None: could not ask (host unreachable, no zmx there, ...).
fn zmx_list(host: &str) -> Option<HashMap<String, Session>> {
    let mut out = HashMap::new();
    let mut cmd = if host == local_host() {
        let mut c = std::process::Command::new("zmx");
        c.arg("ls");
        c
    } else if host_ok(host) {
        let mut c = std::process::Command::new("ssh");
        c.args(call_ssh_opts(ssh_keepalive())).args(["--", host]);
        c.arg(remote_cmd("zmx ls"));
        c
    } else {
        return None;
    };
    let Ok(o) = cmd.env_remove("ZMX_SESSION").stdin(std::process::Stdio::null()).output() else {
        return None;
    };
    if !o.status.success() {
        return None;
    }
    for line in String::from_utf8_lossy(&o.stdout).lines() {
        let (mut name, mut info) = (None, Session::default());
        let (mut access, mut old_access) = (None, None);
        let label = |field: &str, label: &str| -> Option<u64> {
            Some(field.strip_prefix(label)?.strip_prefix('=')?.parse().unwrap_or(0))
        };
        for field in line.split('\t') {
            let field = field.trim(); // the first field is indented
            if let Some(v) = field.strip_prefix("name=") {
                name = Some(v.to_string());
            } else if let Some(v) = field.strip_prefix("cwd=file://") {
                info.cwd = v.find('/').map(|i| v[i..].to_string()).unwrap_or_default();
            } else if let Some(v) = field.strip_prefix("created=") {
                info.created = v.parse().unwrap_or(0);
            } else if let Some(v) = field.strip_prefix("clients=") {
                info.clients = v.parse().unwrap_or(0);
            } else if let Some(v) = label(field, ACCESS_LABEL) {
                access = Some(v);
            } else if let Some(v) = label(field, OLD_ACCESS_LABEL) {
                old_access = Some(v);
            }
        }
        info.access = access.or(old_access).unwrap_or(0);
        if let Some(n) = name {
            out.insert(n, info);
        }
    }
    Some(out)
}

fn zmx_sessions(host: &str) -> HashMap<String, Session> {
    zmx_list(host).unwrap_or_default()
}

/// End a zmx session (and with it every client attached to it).
fn zmx_kill(host: &str, session: &str) {
    if !session_ok(session) {
        return;
    }
    let mut cmd = if host == local_host() {
        let mut c = std::process::Command::new("zmx");
        c.args(["kill", session]);
        c
    } else if host_ok(host) {
        let mut c = std::process::Command::new("ssh");
        c.args(call_ssh_opts(ssh_keepalive())).args(["--", host]);
        c.arg(remote_cmd(&format!("zmx kill {}", sh_quote(session))));
        c
    } else {
        return;
    };
    let _ = cmd.env_remove("ZMX_SESSION").stdin(std::process::Stdio::null()).output();
}

/// A session name we are willing to pass on a command line.
fn session_ok(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('-')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
}

fn label(id: u32, pane: &Pane) -> String {
    match pane {
        Pane::Terminal { .. } => format!("term-{id}"),
        Pane::Site { .. } => format!("site-{id}"),
        Pane::Dashboard => format!("dash-{id}"),
    }
}

fn pane_id(webview: &Webview) -> Result<u32, String> {
    webview
        .label()
        .rsplit('-')
        .next()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| format!("not a pane: {}", webview.label()))
}

fn title(pane: Option<&Pane>) -> String {
    match pane {
        Some(Pane::Terminal { session, .. }) => session.clone(),
        Some(Pane::Site { url }) => url
            .split("://")
            .nth(1)
            .and_then(|s| s.split('/').next())
            .unwrap_or(url)
            .to_string(),
        Some(Pane::Dashboard) => "dashboard".into(),
        None => "?".into(),
    }
}

/// Label of a chrome webview of OS window `os` (`w3` -> `frame-3`).
fn chrome(os: &str, kind: &str) -> String {
    format!("{kind}-{}", os.trim_start_matches('w'))
}

fn is_pane_label(label: &str) -> bool {
    ["term-", "site-", "dash-"].iter().any(|p| label.starts_with(p))
}

impl Inner {
    /// The panes of every window of the workspace (open here or not).
    fn all_leaves(&self) -> Vec<(u32, Pane)> {
        let mut out = Vec::new();
        self.ws.windows.iter().flat_map(|w| &w.tabs).for_each(|t| t.layout.leaves(&mut out));
        out
    }

    fn win_leaves(&self, win: &str) -> Vec<(u32, Pane)> {
        let mut out = Vec::new();
        if let Some(w) = self.win(win) {
            w.tabs.iter().for_each(|t| t.layout.leaves(&mut out));
        }
        out
    }

    fn find(&self, id: u32) -> Option<&Pane> {
        self.ws.windows.iter().flat_map(|w| &w.tabs).find_map(|t| t.layout.find(id))
    }

    fn win(&self, id: &str) -> Option<&Win> {
        self.ws.windows.iter().find(|w| w.id == id)
    }

    fn win_mut(&mut self, id: &str) -> Option<&mut Win> {
        self.ws.windows.iter_mut().find(|w| w.id == id)
    }

    /// Where pane `id` is: (window id, tab index).
    fn place(&self, id: u32) -> Option<(String, usize)> {
        self.ws.windows.iter().find_map(|w| {
            let tab = w.tabs.iter().position(|t| t.layout.find(id).is_some())?;
            Some((w.id.clone(), tab))
        })
    }

    /// The window OS window `os` shows (None: the window list, or no such OS window).
    fn win_of_os(&self, os: &str) -> Option<String> {
        self.os.get(os).and_then(|o| o.win.clone())
    }

    /// The OS window that shows window `win`, if it is open here.
    fn os_of_win(&self, win: &str) -> Option<String> {
        self.os.iter().find(|(_, o)| o.win.as_deref() == Some(win)).map(|(l, _)| l.clone())
    }

    /// Index of the tab window `win` shows (local: each machine looks where it likes).
    fn cur(&self, win: &str) -> usize {
        let n = self.win(win).map_or(0, |w| w.tabs.len());
        self.local.windows.get(win).map_or(0, |l| l.current_tab).min(n.saturating_sub(1))
    }

    fn set_cur(&mut self, win: &str, tab: usize) {
        self.local.windows.entry(win.to_string()).or_default().current_tab = tab;
        self.unsaved = true;
    }

    fn current(&mut self, win: &str) -> Option<&mut Tab> {
        let i = self.cur(win);
        self.win_mut(win)?.tabs.get_mut(i)
    }

    /// Window `win` changed here: new revision, to be saved and published.
    fn touch(&mut self, win: &str) {
        if let Some(w) = self.win_mut(win) {
            w.revision += 1;
            w.updated_at = now().max(w.updated_at + 1);
        }
        self.dirty.insert(win.to_string());
        self.unsaved = true;
    }

    /// The index changed here (workspace name, hosts, the list of windows or a name in it).
    fn touch_index(&mut self) {
        self.ws.revision += 1;
        self.ws.updated_at = now().max(self.ws.updated_at + 1);
        self.index_dirty = true;
        self.unsaved = true;
    }

    /// Make `pane` the one its window shows; returns that window.
    fn show_pane(&mut self, pane: u32) -> Option<String> {
        let (win, tab) = self.place(pane)?;
        self.set_cur(&win, tab);
        if let Some(t) = self.win_mut(&win).and_then(|w| w.tabs.get_mut(tab)) {
            t.focus = pane;
        }
        Some(win)
    }

    /// Host of pane `id` if it is a terminal, else this machine.
    fn host_of(&self, id: Option<u32>) -> String {
        match id.and_then(|i| self.find(i)) {
            Some(Pane::Terminal { host, .. }) => host.clone(),
            _ => local_host(),
        }
    }

    /// A new terminal pane on `host` next to `source`: a session name that
    /// is free there (`sessions` = what runs on that host; names used in any
    /// window of the workspace are taken too), the source session's working
    /// directory.
    fn new_terminal(
        &mut self,
        source: Option<u32>,
        host: &str,
        sessions: &HashMap<String, Session>,
    ) -> Node {
        let used: Vec<String> = self
            .all_leaves()
            .into_iter()
            .filter_map(|(_, p)| match p {
                Pane::Terminal { host: h, session } if h == host => Some(session),
                _ => None,
            })
            .collect();
        let session = (1..)
            .map(|n| format!("{SESSION_PREFIX}-{n}"))
            .find(|s| !sessions.contains_key(s) && !used.contains(s))
            .unwrap();
        let id = self.next_id;
        self.next_id += 1;
        if let Some(Pane::Terminal { host: h, session: src }) = source.and_then(|s| self.find(s)) {
            if h == host {
                if let Some(cwd) = sessions.get(src).map(|s| &s.cwd).filter(|c| !c.is_empty()) {
                    self.cwd.insert(id, cwd.clone());
                }
            }
        }
        Node::Leaf { pane: Pane::Terminal { host: host.to_string(), session }, id }
    }

    /// Forget what is kept per pane id.
    fn forget_pane(&mut self, id: u32) {
        self.cwd.remove(&id);
        self.marks.remove(&id);
        self.titles.remove(&id);
        self.status.remove(&id);
        self.notified.remove(&id);
    }

    /// Take tab `idx` out of window `win`; the current tab stays the same
    /// one where it can. A window left without tabs is removed by `prune`.
    fn take_tab(&mut self, win: &str, idx: usize) -> Option<Tab> {
        let cur = self.cur(win);
        let w = self.win_mut(win)?;
        if idx >= w.tabs.len() {
            return None;
        }
        let tab = w.tabs.remove(idx);
        self.set_cur(win, if idx < cur { cur - 1 } else { cur });
        self.touch(win);
        Some(tab)
    }

    /// Drop pane `id` from the tree (its tab too when it was the last pane).
    fn remove_pane(&mut self, id: u32) {
        let Some((win, idx)) = self.place(id) else { return };
        self.forget_pane(id);
        let Some(rest) =
            self.win(&win).and_then(|w| w.tabs.get(idx)).map(|t| t.layout.clone().remove(id))
        else {
            return;
        };
        match rest {
            Some(layout) => {
                if let Some(t) = self.win_mut(&win).and_then(|w| w.tabs.get_mut(idx)) {
                    if t.focus == id {
                        t.focus = layout.first_leaf();
                    }
                    t.layout = layout;
                }
                self.touch(&win);
            }
            None => {
                self.take_tab(&win, idx);
            }
        }
    }

    /// "Window N" with the first N no window is named after.
    fn default_name(&self) -> String {
        (1..)
            .map(|n| format!("Window {n}"))
            .find(|name| !self.ws.windows.iter().any(|w| w.name == *name))
            .unwrap()
    }

    /// A new window of the workspace holding `tabs`; returns its id.
    fn add_window(&mut self, name: &str, tabs: Vec<Tab>) -> String {
        let id = new_win_id();
        let name = match clean_name(name) {
            n if n.is_empty() => self.default_name(),
            n => n,
        };
        self.ws.windows.push(Win { id: id.clone(), name, revision: 0, updated_at: 0, tabs });
        self.set_cur(&id, 0);
        self.touch(&id);
        self.touch_index();
        id
    }

    /// Take window `id` out of the workspace for good (the deletion came
    /// from a relay: nothing to publish). The OS window showing it goes
    /// away at the next `sync`. Returns its panes.
    fn drop_window(&mut self, id: &str) -> Vec<(u32, Pane)> {
        let leaves = self.win_leaves(id);
        self.ws.windows.retain(|w| w.id != id);
        self.ws.deleted.insert(id.to_string(), now());
        self.local.windows.remove(id);
        self.os.retain(|_, o| o.win.as_deref() != Some(id));
        for (pane, _) in &leaves {
            self.forget_pane(*pane);
        }
        self.unsaved = true;
        leaves
    }

    /// The same, decided here: the others are told (the window's event is
    /// replaced by a deletion mark, the index loses the entry).
    fn delete_window(&mut self, id: &str) -> Vec<(u32, Pane)> {
        let leaves = self.drop_window(id);
        self.dirty.insert(id.to_string());
        self.touch_index();
        leaves
    }

    /// A window whose last tab is gone is removed from the workspace.
    fn prune(&mut self) {
        let empty: Vec<String> =
            self.ws.windows.iter().filter(|w| w.tabs.is_empty()).map(|w| w.id.clone()).collect();
        for id in empty {
            self.delete_window(&id);
        }
    }

    fn used(&mut self, win: &str, open: bool) {
        let l = self.local.windows.entry(win.to_string()).or_default();
        l.open = open;
        l.last_used = now();
        self.unsaved = true;
    }

    /// A new OS window showing `win` (None: the window list); returns its label.
    fn open_os(&mut self, win: Option<String>) -> String {
        let os = format!("w{}", self.next_os);
        self.next_os += 1;
        if let Some(w) = &win {
            self.used(w, true);
        }
        self.os.insert(os.clone(), OsWin { win, palette: false });
        os
    }

    /// OS window `os` is closed: the window it showed stays in the workspace.
    fn close_os(&mut self, os: &str) {
        if let Some(OsWin { win: Some(w), .. }) = self.os.remove(os) {
            self.used(&w, false);
        }
    }

    /// Open window `win` for a request that came from OS window `from`. A
    /// window is never open twice: if it is open, that OS window is the
    /// answer. The window list turns into the window; from a window, a new
    /// OS window is made. Returns the OS window to go to.
    fn show_window(&mut self, from: &str, win: &str) -> String {
        let list = self.os.get(from).is_some_and(|o| o.win.is_none());
        if let Some(there) = self.os_of_win(win) {
            if list {
                self.os.remove(from);
            }
            return there;
        }
        if list {
            self.used(win, true);
            if let Some(o) = self.os.get_mut(from) {
                o.win = Some(win.to_string());
            }
            return from.to_string();
        }
        self.open_os(Some(win.to_string()))
    }

    /// Take what a relay holds under d-tag `d` if it is newer than ours
    /// (returns Greater then; Equal / Less: the remote one is the same /
    /// older, or not usable). Each event is compared on its own, so changes
    /// to different windows made on different machines all survive. Panes
    /// that are in both versions of a window keep their id (their webview
    /// and connection).
    fn merge(&mut self, d: &str, json: &str) -> Ordering {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(json) else { return Ordering::Less };
        if v["version"].as_u64() != Some(FORMAT as u64) {
            return Ordering::Less;
        }
        if d == share::D_INDEX {
            let stamp = (v["revision"].as_u64().unwrap_or(0), v["updated_at"].as_u64().unwrap_or(0));
            let order = stamp.cmp(&(self.ws.revision, self.ws.updated_at));
            if order != Ordering::Greater {
                return order;
            }
            (self.ws.revision, self.ws.updated_at) = stamp;
            if let Some(name) = v["name"].as_str().map(clean_name).filter(|n| !n.is_empty()) {
                self.ws.name = name;
            }
            let strings = |v: &serde_json::Value| -> Vec<String> {
                v.as_array().into_iter().flatten().filter_map(|s| s.as_str()).map(String::from).collect()
            };
            self.ws.hosts = strings(&v["hosts"]).into_iter().filter(|h| host_ok(h)).collect();
            // the order of the windows. Which windows exist is not decided
            // here but by the windows' own events: ours that the index does
            // not name stay (at the end).
            let mut old = std::mem::take(&mut self.ws.windows);
            for entry in v["windows"].as_array().into_iter().flatten() {
                if let Some(i) = old.iter().position(|w| Some(w.id.as_str()) == entry["id"].as_str()) {
                    self.ws.windows.push(old.remove(i));
                }
            }
            self.ws.windows.append(&mut old);
            eprintln!("teleportty: took index revision {} from the relays", stamp.0);
            self.unsaved = true;
            return Ordering::Greater;
        }
        let Some(id) = d.strip_prefix(share::D_WINDOW).filter(|id| win_id_ok(id)) else {
            return Ordering::Less;
        };
        if v["deleted"].as_bool() == Some(true) {
            if self.ws.deleted.contains_key(id) {
                return Ordering::Equal;
            }
            // deleted elsewhere (its sessions were ended there)
            self.drop_window(id);
            eprintln!("teleportty: window {id} was deleted on another machine");
            return Ordering::Greater;
        }
        if self.ws.deleted.contains_key(id) {
            return Ordering::Less; // deleted here: that is final
        }
        let Ok(mut remote) = serde_json::from_value::<Win>(v) else { return Ordering::Less };
        if remote.id != id || remote.tabs.is_empty() {
            return Ordering::Less;
        }
        remote.name = clean_name(&remote.name);
        let mut next = self.next_id;
        match self.ws.windows.iter().position(|w| w.id == id) {
            Some(i) => {
                let ours = &self.ws.windows[i];
                let order = (remote.revision, remote.updated_at).cmp(&(ours.revision, ours.updated_at));
                if order != Ordering::Greater {
                    return order;
                }
                let mut old = Vec::new();
                ours.tabs.iter().for_each(|t| t.layout.leaves(&mut old));
                for (n, t) in remote.tabs.iter_mut().enumerate() {
                    t.layout.adopt_ids(&mut old, &mut next);
                    let kept = ours.tabs.get(n).map(|o| o.focus);
                    t.focus = kept
                        .filter(|f| t.layout.find(*f).is_some())
                        .unwrap_or_else(|| t.layout.first_leaf());
                }
                eprintln!("teleportty: took window {id} revision {} from the relays", remote.revision);
                self.ws.windows[i] = remote;
                // panes that are gone (their connection is dropped by `sync`; the sessions stay)
                for (pane, _) in old {
                    self.forget_pane(pane);
                }
            }
            None => {
                for t in &mut remote.tabs {
                    t.layout.assign_ids(&mut next);
                    t.focus = t.layout.first_leaf();
                }
                eprintln!("teleportty: new window {id} revision {} from the relays", remote.revision);
                self.ws.windows.push(remote);
            }
        }
        self.next_id = next;
        self.unsaved = true;
        Ordering::Greater
    }

    /// The two state files as they should be now: (path, text) each.
    fn state_files(&mut self) -> Vec<(PathBuf, String)> {
        // local entries of windows that are gone
        let ids: HashSet<String> = self.ws.windows.iter().map(|w| w.id.clone()).collect();
        self.local.windows.retain(|id, _| ids.contains(id));
        for w in &self.ws.windows {
            let l = self.local.windows.entry(w.id.clone()).or_default();
            l.current_tab = l.current_tab.min(w.tabs.len().saturating_sub(1));
            l.focus = w
                .tabs
                .iter()
                .map(|t| {
                    let mut leaves = Vec::new();
                    t.layout.leaves(&mut leaves);
                    leaves.iter().position(|(id, _)| *id == t.focus).unwrap_or(0)
                })
                .collect();
        }
        let text = |v: serde_json::Result<String>| v.unwrap_or_default() + "\n";
        vec![
            (ws_path(&self.uuid), text(serde_json::to_string_pretty(&self.ws))),
            (local_path(&self.uuid), text(serde_json::to_string_pretty(&self.local))),
        ]
    }
}

/// The state to start with: workspace `uuid` as it was saved (`ws`, `local`),
/// or an empty one. No OS window yet.
fn load(uuid: String, ws: Option<Workspace>, local: Local) -> Inner {
    let mut inner = Inner {
        uuid,
        ws: ws.unwrap_or(Workspace {
            version: FORMAT,
            name: "default".into(),
            revision: 0,
            updated_at: 0,
            hosts: vec![],
            windows: vec![],
            deleted: BTreeMap::new(),
        }),
        local,
        os: BTreeMap::new(),
        next_os: 1,
        next_id: 1,
        ptys: HashMap::new(),
        next_serial: 0,
        links: HashMap::new(),
        host_gate: HashMap::new(),
        cwd: HashMap::new(),
        marks: HashSet::new(),
        titles: HashMap::new(),
        status: HashMap::new(),
        notified: HashMap::new(),
        last_need: None,
        note: String::new(),
        unsaved: false,
        index_dirty: false,
        dirty: HashSet::new(),
    };
    let mut next = inner.next_id;
    for w in &mut inner.ws.windows {
        let saved = inner.local.windows.get(&w.id);
        for (n, t) in w.tabs.iter_mut().enumerate() {
            t.layout.assign_ids(&mut next);
            let mut leaves = Vec::new();
            t.layout.leaves(&mut leaves);
            t.focus = saved
                .and_then(|l| l.focus.get(n))
                .and_then(|pos| leaves.get(*pos))
                .map_or(t.layout.first_leaf(), |(id, _)| *id);
        }
    }
    inner.next_id = next;
    inner
}

// ---------------------------------------------------------------- sharing

/// What `share.rs` sends for one event: (d-tag, JSON, created_at, what it is for the log).
type Payload = (String, String, u64, String);

/// The index event: workspace name, hosts, the windows in order (id and
/// name). Nothing local is in here.
fn index_payload(inner: &Inner) -> Payload {
    let windows: Vec<_> = inner
        .ws
        .windows
        .iter()
        .map(|w| serde_json::json!({ "id": w.id, "name": w.name }))
        .collect();
    let v = serde_json::json!({
        "version": FORMAT,
        "name": inner.ws.name,
        "hosts": inner.ws.hosts,
        "windows": windows,
        "revision": inner.ws.revision,
        "updated_at": inner.ws.updated_at,
    });
    (
        share::D_INDEX.to_string(),
        v.to_string(),
        inner.ws.updated_at,
        format!("index revision {}", inner.ws.revision),
    )
}

/// The event of window `id`: the window (`Win` holds shared fields only),
/// or the mark that it was deleted.
fn window_payload(inner: &Inner, id: &str) -> Option<Payload> {
    let d = format!("{}{id}", share::D_WINDOW);
    if let Some(w) = inner.win(id) {
        let mut v = serde_json::to_value(w).ok()?;
        v.as_object_mut()?.insert("version".into(), FORMAT.into());
        return Some((d, v.to_string(), w.updated_at, format!("window {id} revision {}", w.revision)));
    }
    let at = *inner.ws.deleted.get(id)?;
    let v = serde_json::json!({ "version": FORMAT, "id": id, "deleted": true, "updated_at": at });
    Some((d, v.to_string(), at, format!("window {id} deleted")))
}

/// What has changed here since the last call and has to go to the relays.
/// Empty unless the workspace is shared.
fn share_payloads(app: &AppHandle) -> Vec<Payload> {
    let shared = app.state::<Shared>();
    let mut inner = shared.0.lock().unwrap();
    let mut out = Vec::new();
    let mut ids: Vec<String> = inner.dirty.drain().collect();
    ids.sort();
    let index = std::mem::take(&mut inner.index_dirty);
    if !inner.local.shared {
        return out;
    }
    out.extend(ids.iter().filter_map(|id| window_payload(&inner, id)));
    if index {
        out.push(index_payload(&inner));
    }
    out
}

/// Start of sharing: `found` is every copy the relays hold, as (d-tag,
/// JSON). Take what is newer there; mark for publishing what is newer here
/// or missing there.
fn share_begin(app: &AppHandle, found: &[(String, String)]) {
    let changed = {
        let shared = app.state::<Shared>();
        let mut inner = shared.0.lock().unwrap();
        // per d-tag: the best any relay has, compared with ours
        let mut best: HashMap<&str, Ordering> = HashMap::new();
        // the windows first, so that the index can put them in order
        let (index, windows): (Vec<_>, Vec<_>) = found.iter().partition(|(d, _)| d.as_str() == share::D_INDEX);
        for (d, json) in windows.into_iter().chain(index) {
            let order = inner.merge(d, json);
            let e = best.entry(d.as_str()).or_insert(order);
            *e = (*e).max(order);
        }
        let stale = |d: &str| best.get(d).is_none_or(|o| *o == Ordering::Less);
        inner.index_dirty = stale(share::D_INDEX);
        inner.dirty = inner
            .ws
            .windows
            .iter()
            .map(|w| w.id.clone())
            .filter(|id| stale(&format!("{}{id}", share::D_WINDOW)))
            .collect();
        // deleted here, alive on a relay: say it again
        let gone: Vec<String> = inner
            .ws
            .deleted
            .keys()
            .filter(|id| best.get(format!("{}{id}", share::D_WINDOW).as_str()) == Some(&Ordering::Less))
            .cloned()
            .collect();
        inner.dirty.extend(gone);
        best.values().any(|o| *o == Ordering::Greater)
    };
    if changed {
        sync(app, Focus::All);
    }
}

/// One event came from a relay while running.
fn apply_remote(app: &AppHandle, d: &str, json: &str) {
    let order = app.state::<Shared>().0.lock().unwrap().merge(d, json);
    if order == Ordering::Greater {
        sync(app, Focus::All);
    }
}

// ---------------------------------------------------------------- windows

fn window_size(app: &AppHandle, os: &str) -> Option<(f64, f64)> {
    let w = app.get_window(os)?;
    let scale = w.scale_factor().ok()?;
    let s = w.inner_size().ok()?;
    Some((s.width as f64 / scale, s.height as f64 / scale))
}

fn pane_area((w, h): (f64, f64)) -> Rect {
    Rect { x: 0.0, y: bar_h(), w, h: (h - bar_h()).max(1.0) }
}

#[derive(Serialize, Clone)]
struct TabInfo {
    title: String,
    /// host of the focused pane when it is another machine, else empty
    host: String,
    /// ok (connected) | warn (not connected, or a pane of the tab is connecting again) | site (a page)
    state: &'static str,
    panes: usize,
    /// a pane of this tab rang, notified or finished while the tab was not
    /// showing, or its program is blocked or has failed (for as long as it is)
    attention: bool,
    /// the most urgent program status of its panes: "" | working | done | error | blocked
    status: &'static str,
    /// the title set by the program in the focused pane (OSC 0 / 2), or empty
    note: String,
}

#[derive(Serialize, Clone)]
struct TabsPayload {
    /// the tab bar this is for (events reach every webview)
    to: String,
    /// name of the window
    window: String,
    tabs: Vec<TabInfo>,
    current: usize,
    shared: bool,
}

/// What the tab bar of OS window `os` shows.
fn tabs_payload(inner: &Inner, os: &str) -> TabsPayload {
    let local = local_host();
    let win = inner.win_of_os(os).and_then(|id| inner.win(&id));
    let tabs = win
        .iter()
        .flat_map(|w| &w.tabs)
        .map(|t| {
            let pane = t.layout.find(t.focus);
            let mut leaves = Vec::new();
            t.layout.leaves(&mut leaves);
            let status = leaves.iter().filter_map(|(id, _)| inner.shown(*id)).map(|s| s.state).max_by_key(|s| s.urgency());
            TabInfo {
                title: title(pane),
                note: inner.titles.get(&t.focus).cloned().unwrap_or_default(),
                attention: leaves.iter().any(|(id, _)| inner.marks.contains(id))
                    || matches!(status, Some(status::State::Blocked | status::State::Error)),
                status: status.map_or("", |s| s.name()),
                host: match pane {
                    Some(Pane::Terminal { host, .. }) if *host != local => host.clone(),
                    _ => String::new(),
                },
                state: match pane {
                    // a pane of the tab (focused or not) waits for its connection
                    _ if leaves.iter().any(|(id, _)| inner.links.get(id).is_some_and(|l| l.state != LinkState::Up)) => {
                        "warn"
                    }
                    Some(Pane::Terminal { .. }) if inner.ptys.contains_key(&t.focus) => "ok",
                    Some(Pane::Terminal { .. }) => "warn",
                    _ => "site",
                },
                panes: leaves.len(),
            }
        })
        .collect();
    TabsPayload {
        to: chrome(os, "frame"),
        window: win.map(|w| w.name.clone()).unwrap_or_default(),
        tabs,
        current: win.map_or(0, |w| inner.cur(&w.id)),
        shared: inner.local.shared,
    }
}

/// The tabs that are showing (the current one of every open window) have
/// been seen: drop their marks.
fn settle(inner: &mut Inner) {
    if inner.marks.is_empty() {
        return;
    }
    let wins: Vec<String> = inner.os.values().filter_map(|o| o.win.clone()).collect();
    for win in wins {
        let mut seen = Vec::new();
        if let Some(t) = inner.current(&win) {
            t.layout.leaves(&mut seen);
        }
        for (id, _) in seen {
            inner.marks.remove(&id);
        }
    }
}

/// How every pane page marks itself, by webview label: "single" (alone in its
/// tab: nothing is marked), "active" (the pane its split tab has the focus
/// on) or "inactive" (the others: dimmed). It follows the model and not the
/// keyboard focus: the palette, the window list or another application taking
/// the keyboard leaves it as it is.
fn pane_states(inner: &Inner) -> HashMap<String, &'static str> {
    let mut out = HashMap::new();
    for t in inner.ws.windows.iter().flat_map(|w| &w.tabs) {
        let mut leaves = Vec::new();
        t.layout.leaves(&mut leaves);
        let split = leaves.len() > 1;
        for (id, pane) in &leaves {
            let state = match (split, *id == t.focus) {
                (false, _) => "single",
                (true, true) => "active",
                (true, false) => "inactive",
            };
            out.insert(label(*id, pane), state);
        }
    }
    out
}

/// Tell the pane pages which of them is the active one (sites get nothing:
/// they have no listener).
fn emit_panes(app: &AppHandle, states: HashMap<String, &'static str>) {
    let _ = app.emit("panes", states);
}

/// Tell every tab bar what it shows.
fn emit_tabs(app: &AppHandle) {
    let payloads: Vec<TabsPayload> = {
        let shared = app.state::<Shared>();
        let inner = shared.0.lock().unwrap();
        inner.os.keys().map(|os| tabs_payload(&inner, os)).collect()
    };
    for p in payloads {
        let _ = app.emit_to(p.to.clone(), "tabs", p);
    }
}

/// Label of the webview that has the say in OS window `os` when no palette
/// is open: the focused pane of the current tab, or the window list.
fn focused_label(app: &AppHandle, os: &str) -> Option<String> {
    let shared = app.state::<Shared>();
    let mut inner = shared.0.lock().unwrap();
    match inner.win_of_os(os) {
        Some(win) => inner.current(&win).and_then(|t| t.layout.find(t.focus).map(|p| label(t.focus, p))),
        None => inner.os.contains_key(os).then(|| chrome(os, "chooser")),
    }
}

/// Software rendering (`[ui] gpu`). An accelerated webview holds tens of
/// MiB of GPU memory plus several buffers of its own size, keeps them while
/// hidden and after it has shrunk; a software one holds none.
///
/// WebKitGTK takes the choice only before the first load of a view (set
/// later, the view stays black), and the view is made and loaded in one step
/// far below us. So a hook on GTK's "parent-set" signal, which is emitted
/// when the new view is put into its window and before it loads, sets it.
#[cfg(target_os = "linux")]
mod software {
    use gtk::glib::{self, gobject_ffi, prelude::*, translate::*};
    use std::cell::Cell;
    use webkit2gtk::{HardwareAccelerationPolicy, SettingsExt, WebViewExt};

    thread_local! {
        /// the webview being made on this (the main) thread is to be drawn in software
        static WANTED: Cell<bool> = const { Cell::new(false) };
    }

    unsafe extern "C" fn hook(
        _hint: *mut gobject_ffi::GSignalInvocationHint,
        n_values: u32,
        values: *const gobject_ffi::GValue,
        _data: glib::ffi::gpointer,
    ) -> glib::ffi::gboolean {
        if n_values > 0 && WANTED.with(|w| w.get()) {
            // the first value of an emission is the object it is emitted on
            let object: Option<glib::Object> = from_glib_none(gobject_ffi::g_value_get_object(values));
            let settings = object.and_then(|o| o.downcast::<webkit2gtk::WebView>().ok()).and_then(|v| v.settings());
            if let Some(settings) = settings {
                settings.set_hardware_acceleration_policy(HardwareAccelerationPolicy::Never);
            }
        }
        glib::ffi::GTRUE // stay installed
    }

    /// Once, on the main thread, after GTK has started.
    pub fn install() {
        unsafe {
            let signal = gobject_ffi::g_signal_lookup(c"parent-set".as_ptr(), gtk::Widget::static_type().into_glib());
            if signal != 0 {
                gobject_ffi::g_signal_add_emission_hook(signal, 0, Some(hook), std::ptr::null_mut(), None);
            }
        }
    }

    /// Run `make`, which makes one webview, on the main thread.
    pub fn making<T>(software: bool, make: impl FnOnce() -> T) -> T {
        WANTED.with(|w| w.set(software));
        let made = make();
        WANTED.with(|w| w.set(false));
        made
    }
}

#[cfg(not(target_os = "linux"))]
mod software {
    pub fn install() {}
    pub fn making<T>(_software: bool, make: impl FnOnce() -> T) -> T {
        make()
    }
}

/// Add a webview to `window`; `software`: drawn without the GPU. Like
/// `add_child`, it returns when the webview is there.
fn add_webview(
    window: &tauri::Window,
    builder: WebviewBuilder<tauri::Wry>,
    position: LogicalPosition<f64>,
    size: LogicalSize<f64>,
    software: bool,
) -> Option<Webview> {
    let (tx, rx) = std::sync::mpsc::channel();
    let target = window.clone();
    // (on the main thread this runs at once)
    let _ = window.run_on_main_thread(move || {
        let made = software::making(software, || target.add_child(builder, position, size));
        let _ = tx.send(made.ok());
    });
    rx.recv().ok().flatten()
}

/// Show or hide the palette of OS window `os`, the launcher laid over the
/// panes. It is one webview that lives as long as the window, and is drawn
/// above the others (`palette_raise`, `lay_over`). `mode`: what it opens with ("" the launcher itself;
/// "open_window", "new_window", "rename_window", "delete_window", "move_tab").
fn palette_set(app: &AppHandle, os: &str, open: bool, mode: &str) {
    let was = {
        let shared = app.state::<Shared>();
        let mut inner = shared.0.lock().unwrap();
        match inner.os.get_mut(os) {
            // (the window list has no palette)
            Some(o) if o.win.is_some() => std::mem::replace(&mut o.palette, open),
            _ => return,
        }
    };
    let name = chrome(os, "palette");
    let Some(palette) = app.get_webview(&name) else { return };
    if open {
        if !was {
            palette_raise(app, os);
            let _ = palette.show();
        }
        let _ = palette.set_focus();
        let _ = app.emit_to(name.clone(), "palette_open", serde_json::json!({ "to": name, "mode": mode }));
    } else if was {
        let _ = palette.hide();
        if let Some(wv) = focused_label(app, os).and_then(|l| app.get_webview(&l)) {
            let _ = wv.set_focus();
        }
    }
}

fn palette_raise(app: &AppHandle, os: &str) {
    let Some(palette) = app.get_webview(&chrome(os, "palette")) else { return };
    let (w, h) = window_size(app, os).unwrap_or(DEFAULT_SIZE);
    if app.state::<config::Config>().gpu == config::Gpu::On {
        // drawn with the GPU, it is transparent and not laid over by `lay_over`: webviews stack
        // in the order they were added, so adding it again puts it on top
        if let Some(window) = app.get_window(os) {
            let _ = palette.reparent(&window);
        }
    }
    let _ = palette.set_position(LogicalPosition::new(0.0, 0.0));
    let _ = palette.set_size(LogicalSize::new(w, h));
    // the pointer goes by the order of the GDK windows: above the panes added since
    #[cfg(target_os = "linux")]
    let _ = palette.with_webview(|platform| {
        use gtk::prelude::WidgetExt;
        let widget = platform.inner();
        if let Some(window) = widget.window() {
            window.raise();
        }
        widget.queue_draw();
    });
}

/// Where the box of the palette is in its page, by OS window: x, y, width,
/// height, corner radius (CSS px). The page tells it (`palette_box`).
static PALETTE_BOX: Mutex<BTreeMap<String, [f64; 5]>> = Mutex::new(BTreeMap::new());
/// how much the palette darkens what is under it
const SCRIM: f64 = 0.45;

/// From the palette: its box is here now.
#[tauri::command]
fn palette_box(webview: Webview, x: f64, y: f64, w: f64, h: f64, r: f64) {
    let rect = [x, y, w, h, r];
    if !rect.iter().all(|n| n.is_finite() && *n >= 0.0) {
        return;
    }
    PALETTE_BOX.lock().unwrap().insert(os_of(&webview), rect);
    #[cfg(target_os = "linux")]
    let _ = webview.with_webview(|platform| gtk::prelude::WidgetExt::queue_draw(&platform.inner()));
}

/// Lay the palette of OS window `os` over the other webviews of its window:
/// they are darkened, and of the palette's page only its box is drawn (no
/// shadow: GTK has no blur, and the darkening sets the box off well enough).
///
/// The page cannot do this itself with a transparent background: a webview
/// drawn in software that has one shows only the parts that changed last
/// (WebKitGTK 2.54 clears the whole picture for every frame and repaints
/// only what changed). So the webview is opaque, and the window's container
/// draws it clipped to the box. The container also decides the order: GTK
/// draws its children in the order they were added, and panes are added
/// after the palette. (Not for a webview drawn with the GPU: that one does
/// not keep to the clip, and can be transparent.)
#[cfg(target_os = "linux")]
fn lay_over(palette: &Webview, os: &str) {
    use gtk::cairo;
    fn rounded(cr: &cairo::Context, x: f64, y: f64, w: f64, h: f64, r: f64) {
        use std::f64::consts::{FRAC_PI_2, PI};
        let r = r.min(w / 2.0).min(h / 2.0);
        cr.new_sub_path();
        cr.arc(x + w - r, y + r, r, -FRAC_PI_2, 0.0);
        cr.arc(x + w - r, y + h - r, r, 0.0, FRAC_PI_2);
        cr.arc(x + r, y + h - r, r, FRAC_PI_2, PI);
        cr.arc(x + r, y + r, r, PI, PI + FRAC_PI_2);
        cr.close_path();
    }
    fn draw(parent: &gtk::Container, palette: &gtk::Widget, rect: Option<[f64; 5]>, cr: &cairo::Context) -> Result<(), cairo::Error> {
        use gtk::prelude::*;
        cr.save()?;
        cr.set_source_rgba(0.0, 0.0, 0.0, SCRIM);
        cr.paint()?;
        cr.restore()?;
        let Some([x, y, w, h, r]) = rect else { return Ok(()) };
        let at = palette.allocation();
        let (x, y) = (x + at.x() as f64, y + at.y() as f64);
        // (one pixel more: the line the page draws around its box)
        cr.save()?;
        rounded(cr, x - 1.0, y - 1.0, w + 2.0, h + 2.0, r + 1.0);
        cr.clip();
        parent.propagate_draw(palette, cr);
        cr.restore()
    }
    fn accelerated(widget: &gtk::Widget) -> bool {
        use gtk::prelude::*;
        use webkit2gtk::{HardwareAccelerationPolicy, SettingsExt, WebViewExt};
        widget
            .downcast_ref::<webkit2gtk::WebView>()
            .and_then(WebViewExt::settings)
            .is_some_and(|settings| settings.hardware_acceleration_policy() != HardwareAccelerationPolicy::Never)
    }
    let os = os.to_string();
    let _ = palette.with_webview(move |platform| {
        use gtk::prelude::*;
        let palette: gtk::Widget = platform.inner().upcast();
        let Some(parent) = palette.parent().and_then(|p| p.downcast::<gtk::Container>().ok()) else { return };
        let palette = palette.downgrade();
        parent.connect_draw(move |parent, cr| {
            let children = parent.children();
            let palette = palette.upgrade().filter(|p| children.contains(p) && p.is_visible());
            for child in children.iter().filter(|c| Some(*c) != palette.as_ref()) {
                parent.propagate_draw(child, cr);
                if palette.is_some() && child.is_visible() && accelerated(child) {
                    // GDK puts a webview drawn with the GPU (a site) under this picture, which
                    // still has the window's background there: take that away, or the
                    // darkening below would be laid over the background instead of the site
                    let at = child.allocation();
                    let _ = cr.save();
                    cr.rectangle(at.x() as f64, at.y() as f64, at.width() as f64, at.height() as f64);
                    cr.set_operator(cairo::Operator::Clear);
                    let _ = cr.fill();
                    let _ = cr.restore();
                }
            }
            if let Some(palette) = palette {
                let rect = PALETTE_BOX.lock().unwrap().get(&os).copied();
                let _ = draw(parent, &palette, rect, cr);
            }
            // (instead of the container's own drawing)
            gtk::glib::Propagation::Stop
        });
    });
}

#[cfg(not(target_os = "linux"))]
fn lay_over(_palette: &Webview, _os: &str) {}

/// Bring OS window `os` to the front (as far as the window system lets a
/// program do that).
fn raise(app: &AppHandle, os: &str) {
    if let Some(w) = app.get_window(os) {
        // (not `show`: it would show every webview in it, the hidden ones too)
        let _ = w.unminimize();
        let _ = w.set_focus();
    }
}

/// What `sync` does for one OS window.
struct Plan {
    os: String,
    /// it shows a window (else the window list)
    bound: bool,
    /// the OS window is there already
    exists: bool,
    title: String,
    size: (f64, f64),
    /// every pane of its window
    panes: Vec<(u32, Pane)>,
    /// the panes of the current tab, with their place
    placed: Vec<(u32, Rect)>,
    focus_id: Option<u32>,
    payload: TabsPayload,
    palette: bool,
}

/// Make OS window `plan.os` with its chrome: the tab bar, the palette
/// (hidden until asked for) and, while it shows no window, the window list.
fn create_os(app: &AppHandle, plan: &Plan) {
    let config = app.state::<config::Config>();
    let hairline = config.hairline;
    let (w, h) = plan.size;
    let window = match WindowBuilder::new(app, &plan.os)
        .title(&plan.title)
        .inner_size(w, h)
        // shows through the 1px gaps between panes
        .background_color(tauri::window::Color(hairline.0, hairline.1, hairline.2, 255))
        .build()
    {
        Ok(window) => window,
        Err(e) => {
            eprintln!("teleportty: could not open a window: {e}");
            return;
        }
    };
    let page = |kind: &str, file: &str| {
        WebviewBuilder::new(chrome(&plan.os, kind), WebviewUrl::App(file.into()))
            .initialization_script(&config.init_script)
    };
    // our own pages need no GPU
    let software = config.gpu != config::Gpu::On;
    let add = |builder: WebviewBuilder<tauri::Wry>, size: LogicalSize<f64>| {
        add_webview(&window, builder, LogicalPosition::new(0.0, 0.0), size, software)
    };
    add(page("frame", "frame.html"), LogicalSize::new(w, bar_h()));
    let palette = match software {
        // (tells the page that only its box is seen)
        true => page("palette", "palette.html").initialization_script("window.__TELEPORTTY_BOX_ONLY = true;"),
        false => page("palette", "palette.html").transparent(true),
    };
    if let Some(palette) = add(palette, LogicalSize::new(w, h)) {
        let _ = palette.hide();
        if software {
            lay_over(&palette, &plan.os);
        }
    }
    if !plan.bound {
        add(page("chooser", "windows.html"), LogicalSize::new(w, h));
    }
    grab_shortcuts(app, &window);
    let handle = app.clone();
    let os = plan.os.clone();
    window.on_window_event(move |event| match event {
        WindowEvent::Resized(_) => sync(&handle, Focus::No),
        // the close button closes this window on this machine only: its
        // definition and its sessions stay
        WindowEvent::CloseRequested { api, .. } => {
            api.prevent_close();
            let (handle, os) = (handle.clone(), os.clone());
            std::thread::spawn(move || close_window(&handle, &os));
        }
        _ => {}
    });
}

/// Make the OS windows and webviews match the model: create, place,
/// show/hide, close; then tell the tab bars, save, and wake the sharing
/// task. Never holds the state lock while talking to the window system (the
/// main thread may be waiting for that lock).
fn sync(app: &AppHandle, focus: Focus) {
    let sizes: HashMap<String, (f64, f64)> = app
        .windows()
        .keys()
        .filter_map(|os| Some((os.clone(), window_size(app, os)?)))
        .collect();
    let (plans, files, reaped, publish, changed, states) = {
        let shared = app.state::<Shared>();
        let mut inner = shared.0.lock().unwrap();
        inner.prune();
        settle(&mut inner);
        let mut plans = Vec::new();
        let mut wanted: HashSet<u32> = HashSet::new();
        let labels: Vec<String> = inner.os.keys().cloned().collect();
        for os in labels {
            let win = inner.win_of_os(&os);
            let exists = sizes.contains_key(&os);
            let saved = win.as_ref().and_then(|w| inner.local.windows.get(w)).and_then(|l| l.size);
            let size = sizes.get(&os).copied().or(saved).unwrap_or(DEFAULT_SIZE);
            let (mut panes, mut placed, mut focus_id) = (Vec::new(), Vec::new(), None);
            let mut title = "teleportty".to_string();
            if let Some(w) = &win {
                if exists {
                    // remembered for the next time the window is opened (saved with the next change)
                    inner.local.windows.entry(w.clone()).or_default().size = Some(size);
                }
                if let Some(t) = inner.current(w) {
                    t.layout.rects(pane_area(size), &mut placed);
                    focus_id = Some(t.focus);
                }
                panes = inner.win_leaves(w);
                title = format!("{} — teleportty", inner.win(w).map_or("", |x| x.name.as_str()));
            }
            wanted.extend(panes.iter().map(|(id, _)| *id));
            plans.push(Plan {
                payload: tabs_payload(&inner, &os),
                palette: inner.os[&os].palette,
                bound: win.is_some(),
                os,
                exists,
                title,
                size,
                panes,
                placed,
                focus_id,
            });
        }
        // connections of panes that are gone or whose window is closed here
        // (the sessions stay)
        let gone: Vec<u32> = inner.ptys.keys().filter(|id| !wanted.contains(id)).copied().collect();
        let reaped: Vec<PtyHandle> = gone.iter().filter_map(|id| inner.ptys.remove(id)).collect();
        for id in &gone {
            inner.drop_status(*id);
        }
        inner.links.retain(|id, _| wanted.contains(id));
        let changed = std::mem::take(&mut inner.unsaved);
        let files = if changed { inner.state_files() } else { Vec::new() };
        if !inner.local.shared {
            inner.dirty.clear();
            inner.index_dirty = false;
        }
        let publish = inner.index_dirty || !inner.dirty.is_empty();
        (plans, files, reaped, publish, changed, pane_states(&inner))
    };

    for mut p in reaped {
        let _ = p.killer.kill();
    }
    for (path, text) in &files {
        write_file(path, text);
    }
    if plans.is_empty() {
        // the last window is closed: the workspace is saved, the sessions keep running
        app.exit(0);
        return;
    }

    for plan in plans.iter().filter(|p| !p.exists) {
        create_os(app, plan);
    }
    // pane webviews that are no longer wanted, then OS windows
    let wanted: HashSet<String> =
        plans.iter().flat_map(|plan| &plan.panes).map(|(id, p)| label(*id, p)).collect();
    for (lbl, wv) in app.webviews() {
        if is_pane_label(&lbl) && !wanted.contains(&lbl) {
            let _ = wv.close();
        }
    }
    for (os, window) in app.windows() {
        if !plans.iter().any(|p| p.os == os) {
            let _ = window.destroy();
        }
    }

    let config = app.state::<config::Config>();
    for plan in &plans {
        let Some(window) = app.get_window(&plan.os) else { continue };
        if plan.exists {
            let _ = window.set_title(&plan.title);
        }
        if plan.bound {
            // the window list has turned into a window
            if let Some(chooser) = app.get_webview(&chrome(&plan.os, "chooser")) {
                let _ = chooser.close();
            }
        }
        for (id, pane) in &plan.panes {
            let lbl = label(*id, pane);
            if app.get_webview(&lbl).is_some() {
                continue;
            }
            let url = match pane {
                Pane::Terminal { .. } => WebviewUrl::App("term.html".into()),
                Pane::Dashboard => WebviewUrl::App("dashboard.html".into()),
                Pane::Site { url } => match url.parse() {
                    Ok(u) => WebviewUrl::External(u),
                    Err(_) => WebviewUrl::App("term.html".into()),
                },
            };
            let r = plan
                .placed
                .iter()
                .find(|(i, _)| i == id)
                .map(|(_, r)| *r)
                .unwrap_or(pane_area(plan.size));
            let site = matches!(pane, Pane::Site { .. });
            let mut builder = WebviewBuilder::new(&lbl, url);
            if !site {
                // our own pages get the user's colours and keys; sites get nothing
                builder = builder.initialization_script(&config.init_script);
            }
            // a site may need the GPU (WebGL, video); our own pages do not
            let software = match config.gpu {
                config::Gpu::On => false,
                config::Gpu::Sites => !site,
                config::Gpu::Off => true,
            };
            add_webview(&window, builder, LogicalPosition::new(r.x, r.y), LogicalSize::new(r.w, r.h), software);
        }
        if let Some(frame) = app.get_webview(&chrome(&plan.os, "frame")) {
            let _ = frame.set_size(LogicalSize::new(plan.size.0, bar_h()));
        }
        if let Some(chooser) = app.get_webview(&chrome(&plan.os, "chooser")).filter(|_| !plan.bound) {
            let _ = chooser.set_size(LogicalSize::new(plan.size.0, plan.size.1));
        }
        for (id, pane) in &plan.panes {
            let Some(wv) = app.get_webview(&label(*id, pane)) else { continue };
            match plan.placed.iter().find(|(i, _)| i == id) {
                Some((_, r)) => {
                    let _ = wv.set_position(LogicalPosition::new(r.x, r.y));
                    let _ = wv.set_size(LogicalSize::new(r.w.max(1.0), r.h.max(1.0)));
                    let _ = wv.show();
                }
                None => {
                    let _ = wv.hide();
                }
            }
        }
        let wants_focus = match focus {
            Focus::No => false,
            Focus::Os(os) => os == plan.os,
            Focus::All => true,
        };
        if wants_focus && !plan.palette {
            let target = match plan.focus_id {
                Some(id) => plan.panes.iter().find(|(i, _)| *i == id).map(|(i, p)| label(*i, p)),
                None => (!plan.bound).then(|| chrome(&plan.os, "chooser")),
            };
            if let Some(wv) = target.and_then(|l| app.get_webview(&l)) {
                let _ = wv.set_focus();
            }
        }
        let _ = app.emit_to(plan.payload.to.clone(), "tabs", plan.payload.clone());
        if let Some(palette) = app.get_webview(&chrome(&plan.os, "palette")) {
            if plan.palette {
                // panes may have been added above it, the window may have been resized
                palette_raise(app, &plan.os);
                let _ = palette.set_focus();
            } else {
                // (adding a webview to a window shows the ones that were hidden)
                let _ = palette.hide();
            }
        }
    }
    emit_panes(app, states);
    if changed {
        // the window lists (the start list, the palettes) show the workspace
        let _ = app.emit("windows", ());
    }
    if publish {
        if let Some(tx) = app.try_state::<ShareTx>() {
            let _ = tx.0.send(());
        }
    }
}

/// Close OS window `os` on this machine: the window it shows stays in the
/// workspace, its sessions keep running. The last one closed ends the app.
fn close_window(app: &AppHandle, os: &str) {
    app.state::<Shared>().0.lock().unwrap().close_os(os);
    sync(app, Focus::No);
}

/// Close every window of this process and leave. Which windows were open
/// stays in the local file (`--restore` opens them again); the sessions
/// keep running.
fn quit(app: &AppHandle) {
    let files = {
        let shared = app.state::<Shared>();
        let mut inner = shared.0.lock().unwrap();
        let open: Vec<String> = inner.os.values().filter_map(|o| o.win.clone()).collect();
        for win in &open {
            inner.used(win, true);
        }
        // (a workspace nothing was ever done with leaves no file behind)
        let untouched = inner.ws.windows.is_empty() && inner.ws.deleted.is_empty() && !inner.unsaved;
        if untouched { Vec::new() } else { inner.state_files() }
    };
    for (path, text) in &files {
        write_file(path, text);
    }
    app.exit(0);
}

// ---------------------------------------------------------------- PTY

// Output goes to the pane's page over a channel, as raw bytes, and the page
// reports how much of it xterm.js has processed (`pty_ack`). The thread that
// reads the pty stops reading while too much is on its way or waiting in the
// page: the page's backlog stays small, whatever the program prints (xterm.js
// keeps what it has not parsed in memory, several bytes for each byte, and
// throws away what comes in beyond 50 MB). What the program prints meanwhile
// waits on the other side of the pty (in the kernel, and in `zmx attach`,
// which keeps taking output from its session when its terminal does not).

/// The reader stops when more than this many bytes are sent and not yet
/// acknowledged, ...
///
/// (The page takes in what was sent once for each frame it draws, so the
/// difference between the two marks is what it can show per frame. Measured
/// with a pane of 3840x2160 drawn in software, about 8 frames a second, and
/// a program printing 19 MB/s for 4 s: with 1 MiB / 256 KiB the pane was up
/// to date 8.4 s after the program ended, with 2 MiB / 512 KiB 3.6 s, with
/// 4 MiB / 1 MiB 1.1 s, with 8 MiB / 2 MiB 0.6 s; all with the longer
/// parser slice of ui/vendor/PATCHES.md, without it 17.7 s. The page needs
/// 4 to 7 bytes of memory for each byte that waits in it.)
const FLOW_HIGH: usize = 4 << 20;
/// ... and goes on when the page has brought it down to this.
const FLOW_LOW: usize = 1 << 20;
/// While it waits, the reader looks this often whether its pane is still there.
const FLOW_CHECK: Duration = Duration::from_millis(200);
/// No acknowledgement at all for this long: the page is not processing
/// output (it crashed or hangs), or its acknowledgements got lost. What is in
/// flight is written off and reading goes on, so that a pane cannot stay
/// stuck: at most `FLOW_HIGH` bytes more for each such wait.
const FLOW_STALL: Duration = Duration::from_secs(10);
/// Output that follows a message by less than this is gathered until then
/// and sent as one message (a pty hands out about 4 kB for each read; a
/// program that prints a lot would mean thousands of messages a second).
/// Output after a pause is sent at once.
const GATHER: Duration = Duration::from_millis(4);
/// the largest message
const CHUNK: usize = 128 << 10;

/// How much of a pane's output is sent and not yet processed by its page.
struct Flow {
    state: Mutex<FlowState>,
    acked: std::sync::Condvar,
}

struct FlowState {
    in_flight: usize,
    last_ack: Instant,
}

impl Flow {
    fn new() -> Flow {
        Flow {
            state: Mutex::new(FlowState { in_flight: 0, last_ack: Instant::now() }),
            acked: std::sync::Condvar::new(),
        }
    }

    fn sent(&self, n: usize) {
        self.state.lock().unwrap().in_flight += n;
    }

    /// The page has processed `n` bytes more. (More than is in flight: an
    /// acknowledgement for bytes that were written off; it counts for nothing.)
    fn ack(&self, n: usize) {
        let mut state = self.state.lock().unwrap();
        state.in_flight = state.in_flight.saturating_sub(n);
        state.last_ack = Instant::now();
        if state.in_flight <= FLOW_LOW {
            self.acked.notify_all();
        }
    }

    /// Wait until more may be sent. `alive` is asked every `FLOW_CHECK`
    /// (without the lock of the flow held); false when it said no.
    fn wait(&self, alive: impl Fn() -> bool) -> bool {
        let mut state = self.state.lock().unwrap();
        if state.in_flight <= FLOW_HIGH {
            return true;
        }
        let mut since = Instant::now();
        let mut last_ack = state.last_ack;
        loop {
            state = self.acked.wait_timeout(state, FLOW_CHECK).unwrap().0;
            if state.in_flight <= FLOW_LOW {
                return true;
            }
            if state.last_ack != last_ack {
                (last_ack, since) = (state.last_ack, Instant::now());
            } else if since.elapsed() >= FLOW_STALL {
                state.in_flight = 0;
                return true;
            }
            drop(state);
            if !alive() {
                return false;
            }
            state = self.state.lock().unwrap();
        }
    }
}

/// Where the output of a terminal pane goes: the channel of its page (one
/// for each `pty_start`), with the count of what the page has not processed.
#[derive(Clone)]
struct Out {
    on_data: Channel<InvokeResponseBody>,
    flow: Arc<Flow>,
}

impl Out {
    fn new(on_data: Channel<InvokeResponseBody>) -> Out {
        Out { on_data, flow: Arc::new(Flow::new()) }
    }

    /// False: the page is gone.
    fn send(&self, bytes: &[u8]) -> bool {
        self.flow.sent(bytes.len());
        self.on_data.send(InvokeResponseBody::Raw(bytes.to_vec())).is_ok()
    }
}

/// A handle on a pty to ask `readable` with: one of its own, because the
/// pane's is closed when the pane goes, while its thread may still be reading.
#[cfg(target_os = "linux")]
type PollFd = std::os::fd::OwnedFd;
#[cfg(not(target_os = "linux"))]
type PollFd = ();

#[cfg(target_os = "linux")]
fn poll_fd(master: &dyn MasterPty) -> Option<PollFd> {
    let fd = master.as_raw_fd()?;
    // (the fd is open: `master` holds it)
    unsafe { std::os::fd::BorrowedFd::borrow_raw(fd) }.try_clone_to_owned().ok()
}

#[cfg(not(target_os = "linux"))]
fn poll_fd(_master: &dyn MasterPty) -> Option<PollFd> {
    None
}

/// Is there something to read on `fd` within `wait`? (Also true when the
/// other side is closed: the read that follows tells.)
#[cfg(target_os = "linux")]
fn readable(fd: Option<&PollFd>, wait: Duration) -> bool {
    use std::os::fd::AsRawFd;
    let Some(fd) = fd else { return false };
    let mut p = libc::pollfd { fd: fd.as_raw_fd(), events: libc::POLLIN, revents: 0 };
    // (rounded up: a wait of 0 ms would spin until the time is over)
    let ms = wait.as_micros().div_ceil(1000).min(1000) as libc::c_int;
    unsafe { libc::poll(&mut p, 1, ms) > 0 }
}

/// (Without it nothing is gathered: every read is sent as it comes.)
#[cfg(not(target_os = "linux"))]
fn readable(_fd: Option<&PollFd>, _wait: Duration) -> bool {
    false
}

fn pty_size(cols: u16, rows: u16) -> PtySize {
    PtySize { rows: rows.max(1), cols: cols.max(1), pixel_width: 0, pixel_height: 0 }
}

/// How the command of a terminal pane came to its end.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Exit {
    /// the session ended: the pane goes away
    Ended,
    /// the connection to the other machine was lost, or could not be made
    Lost,
    /// the other machine was reached and the command failed there
    Failed,
}

/// `zmx attach` ends with 0 when its session ends, is killed or is detached,
/// and ssh passes that on; ssh itself ends with 255 when the connection
/// fails or breaks. A local pane has no connection to lose.
fn exit_kind(remote: bool, code: u32, signal: bool) -> Exit {
    if !remote {
        Exit::Ended
    } else if signal || code == 255 {
        Exit::Lost
    } else if code == 0 {
        Exit::Ended
    } else {
        Exit::Failed
    }
}

// ---------------------------------------------------------------- links
//
// A terminal pane on another machine has a `Link` while its window is open
// here. One thread (`link_run`) starts the ssh of every link that is due;
// the thread that reads a pane's output puts the link back to waiting when
// ssh ends with a lost connection. The pane's page only shows the state
// (event `link`) and keeps its screen.

/// seconds to wait after the 1st, 2nd, ... attempt in a row that failed
const BACKOFF: [u64; 6] = [1, 2, 4, 8, 15, 30];
/// attempts to one host start this far apart
const STAGGER: Duration = Duration::from_millis(150);
/// what an ssh prints first is held back this long: an attempt that fails
/// says why and ends at once, and that belongs in the note, not on the screen
const HOLD: Duration = Duration::from_millis(250);
/// a connection that held this long starts the waits from the beginning
const HELD: Duration = Duration::from_secs(10);
/// `link_run` looks at the clocks this often ...
const TICK: Duration = Duration::from_secs(1);
/// ... and this much time unaccounted for means the machine was asleep
const ASLEEP: Duration = Duration::from_secs(5);

fn backoff(failures: u32) -> Duration {
    let i = (failures.max(1) as usize - 1).min(BACKOFF.len() - 1);
    Duration::from_secs(BACKOFF[i])
}

/// The last line of what an ssh that failed printed, as the note of the pane.
fn reason_of(output: &[u8]) -> String {
    let text = String::from_utf8_lossy(output);
    let line = text.lines().map(str::trim).rfind(|l| !l.is_empty()).unwrap_or("");
    line.chars().filter(|c| !c.is_control()).take(160).collect()
}

impl Link {
    fn new(host: String, out: Out, cols: u16, rows: u16, now: Instant) -> Link {
        Link {
            host,
            out,
            cols,
            rows,
            state: LinkState::Waiting,
            failures: 0,
            due: now,
            since: now,
            was_up: false,
            reason: String::new(),
        }
    }

    /// An attempt failed, or the connection broke: wait, then try again.
    fn lost(&mut self, reason: String, now: Instant) {
        if self.state == LinkState::Up && now.duration_since(self.since) >= HELD {
            self.failures = 0;
        }
        self.failures += 1;
        self.state = LinkState::Waiting;
        self.due = now + backoff(self.failures);
        self.reason = reason;
    }
}

impl Inner {
    /// The waiting links (of `host`, or all) try again now, with the waits
    /// back at the beginning.
    fn hurry(&mut self, host: Option<&str>, now: Instant) -> Vec<u32> {
        let mut ids = Vec::new();
        for (id, link) in self.links.iter_mut() {
            if link.state == LinkState::Waiting && host.is_none_or(|h| h == link.host) {
                link.failures = 0;
                link.due = now;
                ids.push(*id);
            }
        }
        ids
    }

    /// The links whose attempt starts now: due, and one per host at a time
    /// (the next one of that host `STAGGER` later). They are marked as connecting.
    fn take_due(&mut self, now: Instant) -> Vec<u32> {
        let mut due: Vec<u32> = self
            .links
            .iter()
            .filter(|(_, l)| l.state == LinkState::Waiting && l.due <= now)
            .map(|(id, _)| *id)
            .collect();
        due.sort();
        let mut out = Vec::new();
        for id in due {
            let Some(link) = self.links.get_mut(&id) else { continue };
            if self.host_gate.get(&link.host).is_some_and(|gate| *gate > now) {
                continue;
            }
            self.host_gate.insert(link.host.clone(), now + STAGGER);
            link.state = LinkState::Connecting;
            out.push(id);
        }
        out
    }

    /// How long until `take_due` has something to give (at most `TICK`).
    fn next_due(&self, now: Instant) -> Duration {
        self.links
            .values()
            .filter(|l| l.state == LinkState::Waiting)
            .map(|l| l.due.max(self.host_gate.get(&l.host).copied().unwrap_or(l.due)))
            .map(|at| at.saturating_duration_since(now))
            .min()
            .map_or(TICK, |d| d.min(TICK))
    }
}

/// Wakes `link_run` (a link became due, or should be looked at now).
static LINK_WAKE: std::sync::OnceLock<std::sync::mpsc::Sender<()>> = std::sync::OnceLock::new();
fn link_wake() {
    if let Some(tx) = LINK_WAKE.get() {
        let _ = tx.send(());
    }
}

/// What the page of pane `id` shows about its connection; None: nothing
/// (a local pane, or one whose connection is not ours to make again).
fn link_payload(inner: &Inner, id: u32, now: Instant) -> Option<serde_json::Value> {
    let link = inner.links.get(&id)?;
    Some(serde_json::json!({
        "label": format!("term-{id}"),
        "state": match link.state {
            LinkState::Waiting => "waiting",
            LinkState::Connecting => "connecting",
            LinkState::Up => "up",
        },
        "wait_ms": link.due.saturating_duration_since(now).as_millis() as u64,
        "reason": link.reason,
        "was_up": link.was_up,
    }))
}

/// Tell the pages of these panes, and the tab bars, where the connections stand.
fn emit_links(app: &AppHandle, ids: &[u32]) {
    let payloads: Vec<(u32, serde_json::Value)> = {
        let shared = app.state::<Shared>();
        let inner = shared.0.lock().unwrap();
        let now = Instant::now();
        ids.iter().filter_map(|id| Some((*id, link_payload(&inner, *id, now)?))).collect()
    };
    for (id, p) in payloads {
        let _ = app.emit_to(format!("term-{id}"), "link", p);
    }
    emit_tabs(app);
}

/// The thread behind the links: starts the attempts that are due, and
/// notices that the machine was asleep (more time passed than it waited
/// for, on the clock that stops during sleep or on the one that does not):
/// every waiting link then tries at once.
fn link_run(app: AppHandle, rx: std::sync::mpsc::Receiver<()>) {
    let (mut mono, mut wall) = (Instant::now(), SystemTime::now());
    loop {
        let wait = app.state::<Shared>().0.lock().unwrap().next_due(Instant::now());
        let _ = rx.recv_timeout(wait);
        while rx.try_recv().is_ok() {}
        let passed = mono.elapsed().max(wall.elapsed().unwrap_or_default());
        (mono, wall) = (Instant::now(), SystemTime::now());
        let (mut changed, starts) = {
            let shared = app.state::<Shared>();
            let mut inner = shared.0.lock().unwrap();
            let woken = if passed > wait + ASLEEP { inner.hurry(None, mono) } else { Vec::new() };
            let starts: Vec<(u32, Out, u16, u16)> = inner
                .take_due(mono)
                .into_iter()
                .filter_map(|id| inner.links.get(&id).map(|l| (id, l.out.clone(), l.cols, l.rows)))
                .collect();
            (woken, starts)
        };
        for (id, out, cols, rows) in starts {
            changed.push(id);
            if let Err(e) = pty_spawn(&app, id, out, cols, rows) {
                if let Some(link) = app.state::<Shared>().0.lock().unwrap().links.get_mut(&id) {
                    link.lost(e, Instant::now());
                }
            }
        }
        if !changed.is_empty() {
            emit_links(&app, &changed);
        }
    }
}

/// Try the waiting connections (to `host`, or all) now; panes that gave up
/// (`pty_exit`) start again too.
fn reconnect_now(app: &AppHandle, host: Option<&str>) {
    let ids = app.state::<Shared>().0.lock().unwrap().hurry(host, Instant::now());
    link_wake();
    emit_links(app, &ids);
    let _ = app.emit("reconnect", serde_json::json!({ "host": host.unwrap_or("") }));
}

/// Enter in a pane that waits for its connection: try now, and with it the
/// other panes of that host.
#[tauri::command]
fn link_retry(app: AppHandle, webview: Webview, state: State<Shared>) -> Result<(), String> {
    let id = pane_id(&webview)?;
    let host = state.0.lock().unwrap().links.get(&id).map(|l| l.host.clone());
    if let Some(host) = host {
        reconnect_now(&app, Some(&host));
    }
    Ok(())
}

/// What a terminal page asks after starting: where its connection stands.
#[tauri::command]
fn pane_link(webview: Webview, state: State<Shared>) -> Option<serde_json::Value> {
    let id = pane_id(&webview).ok()?;
    link_payload(&state.0.lock().unwrap(), id, Instant::now())
}

/// A terminal page (new, or loaded again) wants its pane's command running.
/// A local pane gets it at once; a pane on another machine gets a link, and
/// `link_run` makes the connection, now and whenever it is lost.
#[tauri::command]
fn pty_start(
    app: AppHandle,
    webview: Webview,
    state: State<Shared>,
    on_data: Channel<InvokeResponseBody>,
    cols: u16,
    rows: u16,
) -> Result<(), String> {
    let id = pane_id(&webview)?;
    // (a new channel: nothing is in flight on it)
    let out = Out::new(on_data);
    let (host, old) = {
        let mut inner = state.0.lock().unwrap();
        let host = match inner.find(id) {
            Some(Pane::Terminal { host, .. }) => host.clone(),
            _ => return Err("not a terminal pane".into()),
        };
        inner.links.remove(&id);
        // whatever ran in the pane before: its status is not known to hold
        inner.drop_status(id);
        (host, inner.ptys.remove(&id))
    };
    if let Some(mut old) = old {
        let _ = old.killer.kill(); // the page was reloaded
    }
    if host == local_host() {
        return pty_spawn(&app, id, out, cols, rows);
    }
    if !host_ok(&host) {
        return Err(format!("host name not accepted: {host}"));
    }
    state.0.lock().unwrap().links.insert(id, Link::new(host, out, cols, rows, Instant::now()));
    link_wake();
    emit_links(&app, &[id]);
    Ok(())
}

/// Run the command of terminal pane `id` in a new pty: `zmx attach` here,
/// or ssh running it on the pane's host (one attempt of its link).
fn pty_spawn(app: &AppHandle, id: u32, out: Out, cols: u16, rows: u16) -> Result<(), String> {
    let (host, session, cwd) = {
        let shared = app.state::<Shared>();
        let mut inner = shared.0.lock().unwrap();
        let (host, session) = match inner.find(id) {
            Some(Pane::Terminal { host, session }) => (host.clone(), session.clone()),
            _ => return Err("not a terminal pane".into()),
        };
        // (on another machine it is wanted until an attempt gets through)
        let cwd = if host == local_host() { inner.cwd.remove(&id) } else { inner.cwd.get(&id).cloned() };
        (host, session, cwd)
    };
    let remote = host != local_host();

    let pair = native_pty_system().openpty(pty_size(cols, rows)).map_err(|e| e.to_string())?;
    let command = app.state::<config::Config>().command.clone();
    let mut cmd;
    if remote {
        // Another machine: the system ssh runs `zmx attach` there. Name
        // lookup, keys and agent are ssh's business, not ours.
        let cd = cwd.map(|c| format!("cd {} 2>/dev/null; ", sh_quote(&c))).unwrap_or_default();
        cmd = CommandBuilder::new("ssh");
        cmd.args(pane_ssh_opts(ssh_keepalive()));
        cmd.args(["--", &host]);
        let name = sh_quote(&session);
        // the user's command for new sessions, if that machine has it
        let with_command = match command.first() {
            Some(first) => format!(
                "command -v {} >/dev/null 2>&1 && exec zmx attach --labels {ACCESS_LABEL}=$t {name} {}; ",
                sh_quote(first),
                command.iter().map(|c| sh_quote(c)).collect::<Vec<_>>().join(" ")
            ),
            None => String::new(),
        };
        cmd.arg(remote_cmd(&format!(
            "export COLORTERM=truecolor; t=$(date +%s); zmx set {name} {ACCESS_LABEL}=$t >/dev/null 2>&1; \
             {cd}{with_command}exec zmx attach --labels {ACCESS_LABEL}=$t {name}"
        )));
        if let Some(home) = std::env::var_os("HOME") {
            cmd.cwd(home)
        }
    } else {
        // remember the attach on the session (existing one: set; new one: --labels)
        let stamp = format!("{ACCESS_LABEL}={}", now());
        let _ = std::process::Command::new("zmx")
            .args(["set", &session, &stamp])
            .env_remove("ZMX_SESSION")
            .output();
        cmd = CommandBuilder::new("zmx");
        cmd.args(["attach", "--labels", &stamp, &session]);
        // the user's command for new sessions (zmx ignores it for an existing one)
        if let Some(first) = command.first() {
            let found = std::path::Path::new(first).is_file()
                || std::env::var_os("PATH")
                    .is_some_and(|path| std::env::split_paths(&path).any(|dir| dir.join(first).is_file()));
            if found {
                cmd.args(&command);
            } else {
                eprintln!("teleportty: [terminal] command: {first} not found; opening the default shell");
            }
        }
        match cwd.filter(|c| std::path::Path::new(c).is_dir()) {
            Some(c) => cmd.cwd(c),
            None => {
                if let Some(home) = std::env::var_os("HOME") {
                    cmd.cwd(home)
                }
            }
        }
    }
    cmd.env("TERM", "xterm-256color");
    // xterm.js shows 24-bit colour; programs look at this to decide to use it
    cmd.env("COLORTERM", "truecolor");
    // we are not the terminal teleportty was started from
    cmd.env_remove("TERM_PROGRAM");
    cmd.env_remove("TERM_PROGRAM_VERSION");
    // inside a zmx session `zmx attach` would switch that session instead of attaching
    cmd.env_remove("ZMX_SESSION");
    let mut child = pair.slave.spawn_command(cmd).map_err(|e| e.to_string())?;
    drop(pair.slave);
    let mut reader = pair.master.try_clone_reader().map_err(|e| e.to_string())?;
    let mut handle = PtyHandle {
        writer: pair.master.take_writer().map_err(|e| e.to_string())?,
        killer: child.clone_killer(),
        master: pair.master,
        serial: 0,
        out: out.clone(),
    };
    let fd = poll_fd(handle.master.as_ref());
    let serial = {
        let shared = app.state::<Shared>();
        let mut inner = shared.0.lock().unwrap();
        // (the pane may have been closed while ssh was being started)
        if remote && inner.links.get(&id).is_none_or(|l| l.state != LinkState::Connecting) {
            let _ = handle.killer.kill();
            return Ok(());
        }
        inner.next_serial += 1;
        handle.serial = inner.next_serial;
        inner.ptys.insert(id, handle);
        inner.next_serial
    };
    emit_tabs(app);
    let app = app.clone();

    // What the ssh of an attempt says first is held back for a moment (see `HOLD`).
    let held: Arc<Mutex<Option<Vec<u8>>>> = Arc::new(Mutex::new(remote.then(Vec::new)));
    std::thread::spawn(move || {
        // is this still the pane's pty (not closed, not started again)?
        let current = || app.state::<Shared>().0.lock().unwrap().ptys.get(&id).is_some_and(|p| p.serial == serial);
        let mut buf = vec![0u8; CHUNK];
        let mut sent_at: Option<Instant> = None;
        // The pane was closed or started again, or its page is gone: what
        // the command still prints is read and dropped until it has ended
        // (told to end, it may print something more, and it must not be left
        // waiting on a pty that nobody reads).
        let mut dropped = false;
        loop {
            // the page has enough for now: leave the rest in the pty
            if !dropped && !out.flow.wait(current) {
                dropped = true;
            }
            let mut n = match reader.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            if dropped {
                continue;
            }
            // in the middle of a lot of output: gather it for a moment
            let mut ended = false;
            if let Some(until) = sent_at.map(|t| t + GATHER) {
                while n < buf.len() {
                    let left = until.saturating_duration_since(Instant::now());
                    if left.is_zero() || !readable(fd.as_ref(), left) {
                        break;
                    }
                    match reader.read(&mut buf[n..]) {
                        Ok(0) | Err(_) => {
                            ended = true;
                            break;
                        }
                        Ok(more) => n += more,
                    }
                }
            }
            {
                let mut holding = held.lock().unwrap();
                if let Some(kept) = holding.as_mut() {
                    if kept.is_empty() {
                        let (held, out, app) = (held.clone(), out.clone(), app.clone());
                        std::thread::spawn(move || {
                            std::thread::sleep(HOLD);
                            {
                                // (sent with the lock held: what is read next comes after it)
                                let mut holding = held.lock().unwrap();
                                let Some(kept) = holding.take() else { return };
                                // still running: the connection is there (or ssh is asking something)
                                out.send(&kept);
                            }
                            {
                                let shared = app.state::<Shared>();
                                let mut inner = shared.0.lock().unwrap();
                                if !inner.ptys.get(&id).is_some_and(|p| p.serial == serial) {
                                    return;
                                }
                                inner.cwd.remove(&id);
                                if let Some(link) = inner.links.get_mut(&id) {
                                    link.state = LinkState::Up;
                                    link.since = Instant::now();
                                    link.was_up = true;
                                    link.reason.clear();
                                }
                            }
                            emit_links(&app, &[id]);
                        });
                    }
                    kept.extend_from_slice(&buf[..n]);
                } else if out.send(&buf[..n]) {
                    sent_at = Some(Instant::now());
                } else {
                    dropped = true;
                }
            }
            if ended {
                break;
            }
        }
        let (code, signal) = match child.wait() {
            Ok(status) => (status.exit_code(), status.signal().is_some()),
            Err(_) => (255, false),
        };
        let kept = held.lock().unwrap().take();
        // Still registered: it ended by itself. If we killed the client (tab
        // closed, pane gone remotely, started again), the entry is not ours.
        // The session ended (local, or remote with a clean exit): the pane
        // goes away. A connection that failed or broke is made again. A
        // remote command that failed (or `[ssh] reconnect = false`): the
        // pane stays and offers to try again.
        let kind = {
            let shared = app.state::<Shared>();
            let mut inner = shared.0.lock().unwrap();
            if !inner.ptys.get(&id).is_some_and(|p| p.serial == serial) {
                return;
            }
            inner.ptys.remove(&id);
            inner.drop_status(id);
            let mut kind = exit_kind(remote, code, signal);
            if kind == Exit::Lost && !ssh_reconnect() {
                kind = Exit::Failed;
            }
            match (kind, inner.links.get_mut(&id)) {
                (Exit::Lost, Some(link)) => link.lost(reason_of(kept.as_deref().unwrap_or_default()), Instant::now()),
                (Exit::Lost, None) => kind = Exit::Failed,
                _ => {
                    inner.links.remove(&id);
                }
            }
            if kind == Exit::Ended {
                inner.remove_pane(id);
            }
            kind
        };
        match kind {
            Exit::Ended => sync(&app, Focus::All),
            Exit::Lost => {
                link_wake();
                emit_status(&app, id);
                emit_links(&app, &[id]);
            }
            Exit::Failed => {
                emit_status(&app, id);
                // what ssh said is for the user to read
                if let Some(kept) = kept.filter(|k| !k.is_empty()) {
                    out.send(&kept);
                }
                emit_tabs(&app);
                let _ = app.emit_to(
                    format!("term-{id}"),
                    "pty_exit",
                    serde_json::json!({ "label": format!("term-{id}"), "code": code, "host": host }),
                );
            }
        }
    });
    Ok(())
}

/// The page of a terminal pane has processed `n` bytes more of its output.
#[tauri::command]
fn pty_ack(webview: Webview, state: State<Shared>, n: usize) {
    let Ok(id) = pane_id(&webview) else { return };
    let flow = {
        let inner = state.0.lock().unwrap();
        // (a pane on another machine that waits for its connection has no pty)
        let out = inner.ptys.get(&id).map(|p| &p.out).or_else(|| inner.links.get(&id).map(|l| &l.out));
        out.map(|o| o.flow.clone())
    };
    if let Some(flow) = flow {
        flow.ack(n);
    }
}

#[tauri::command]
fn pty_write(webview: Webview, state: State<Shared>, data: String) -> Result<(), String> {
    let id = pane_id(&webview)?;
    if let Some(p) = state.0.lock().unwrap().ptys.get_mut(&id) {
        p.writer.write_all(data.as_bytes()).map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[tauri::command]
fn pty_resize(webview: Webview, state: State<Shared>, cols: u16, rows: u16) -> Result<(), String> {
    let id = pane_id(&webview)?;
    let mut inner = state.0.lock().unwrap();
    // (the next attempt of a pane that is away starts with this size)
    if let Some(link) = inner.links.get_mut(&id) {
        (link.cols, link.rows) = (cols, rows);
    }
    if let Some(p) = inner.ptys.get(&id) {
        p.master.resize(pty_size(cols, rows)).map_err(|e| e.to_string())?;
    }
    Ok(())
}

// ---------------------------------------------------------------- actions

/// The OS window a webview is in.
fn os_of(webview: &Webview) -> String {
    webview.window().label().to_string()
}

#[tauri::command]
fn pane_focused(app: AppHandle, webview: Webview, state: State<Shared>) -> Result<(), String> {
    let id = pane_id(&webview)?;
    let os = os_of(&webview);
    let (payload, states) = {
        let mut inner = state.0.lock().unwrap();
        if let Some(win) = inner.win_of_os(&os) {
            if let Some(t) = inner.current(&win) {
                if t.layout.find(id).is_some() {
                    t.focus = id;
                }
            }
        }
        settle(&mut inner);
        (tabs_payload(&inner, &os), pane_states(&inner))
    };
    let _ = app.emit_to(payload.to.clone(), "tabs", payload);
    emit_panes(&app, states);
    Ok(())
}

/// What a pane page asks when it loads: how it marks itself (see `pane_states`).
#[tauri::command]
fn pane_state(webview: Webview, state: State<Shared>) -> &'static str {
    pane_states(&state.0.lock().unwrap()).get(webview.label()).copied().unwrap_or("single")
}

/// Give the keyboard focus back to where it belongs (the tab bar never
/// keeps it): the palette when it is open, else the current pane.
#[tauri::command]
async fn refocus(app: AppHandle, webview: Webview) -> Result<(), String> {
    let os = os_of(&webview);
    let palette = app.state::<Shared>().0.lock().unwrap().os.get(&os).is_some_and(|o| o.palette);
    let target = if palette { Some(chrome(&os, "palette")) } else { focused_label(&app, &os) };
    if let Some(wv) = target.and_then(|l| app.get_webview(&l)) {
        let _ = wv.set_focus();
    }
    Ok(())
}

#[tauri::command]
async fn palette_close(app: AppHandle, webview: Webview) -> Result<(), String> {
    palette_set(&app, &os_of(&webview), false, "");
    Ok(())
}

/// A program in a pane wants attention: the bell (`kind` "bell") or a
/// notification (`kind` "notify": OSC 9 / OSC 777). A tab that is not showing
/// in its window gets a mark; a notification also goes to the desktop unless
/// the user is looking at that pane's tab.
#[tauri::command]
async fn pane_attention(
    app: AppHandle,
    webview: Webview,
    kind: String,
    title: String,
    body: String,
) -> Result<(), String> {
    let id = pane_id(&webview)?;
    let (showing, place) = {
        let shared = app.state::<Shared>();
        let mut inner = shared.0.lock().unwrap();
        let place = match inner.find(id) {
            Some(Pane::Terminal { host, session }) => format!("{host} · {session}"),
            _ => return Ok(()),
        };
        let showing = inner.place(id).is_some_and(|(win, tab)| inner.cur(&win) == tab);
        if !showing {
            inner.marks.insert(id);
        }
        (showing, place)
    };
    emit_tabs(&app);
    let looking = showing && webview.window().is_focused().unwrap_or(false);
    if kind == "notify" && !looking {
        let clean = |t: &str| t.chars().filter(|c| !c.is_control()).take(300).collect::<String>();
        let (title, body) = (clean(&title), clean(&body));
        let (summary, text) = if title.is_empty() { (place, body) } else { (title, format!("{body}\n{place}")) };
        desktop_notify(&summary, text.trim());
    }
    Ok(())
}

/// A status that asks for the user goes to the desktop at most this often
/// per pane (a program can change its state as fast as it can write).
const NOTIFY_EVERY: Duration = Duration::from_secs(2);

impl Inner {
    /// What pane `id` shows of its program's status (see status.rs).
    fn shown(&self, id: u32) -> Option<&status::Status> {
        self.status.get(&id).and_then(|r| r.top())
    }

    /// The connection of pane `id` ended or is made again: nothing is known
    /// of its program any more (zmx does not repeat a status when a client
    /// attaches). True: the pane showed one.
    fn drop_status(&mut self, id: u32) -> bool {
        self.notified.remove(&id);
        self.status.remove(&id).is_some_and(|r| r.top().is_some())
    }

    /// The panes of the open windows that need the user, in the order of
    /// the windows, their tabs and panes.
    fn needs(&self) -> Vec<status::Need> {
        let mut out = Vec::new();
        let mut position = 0;
        for win in self.os.values().filter_map(|o| o.win.as_deref()) {
            for (id, _) in self.win_leaves(win) {
                if let Some(group) = status::need_group(self.shown(id), self.marks.contains(&id)) {
                    out.push((id, group, position));
                }
                position += 1;
            }
        }
        out
    }
}

/// Tell the page of pane `id` what its label line says about the program.
fn emit_status(app: &AppHandle, id: u32) {
    let payload = {
        let shared = app.state::<Shared>();
        let inner = shared.0.lock().unwrap();
        let shown = inner.shown(id);
        serde_json::json!({
            "label": format!("term-{id}"),
            "state": shown.map_or("", |s| s.state.name()),
            "word": shown.map(|s| s.word()).unwrap_or_default(),
            "text": shown.map_or("", |s| s.text.as_str()),
        })
    };
    let _ = app.emit_to(format!("term-{id}"), "status", payload);
}

/// The program in a pane reports its status, or something ends one. `what`:
/// "7501" (an OSC 7501 report, `data` its payload), "9" (an OSC 9 ; 4
/// progress report), "prompt" (a new shell prompt, OSC 133 A), "typed" (the
/// user typed into the pane), "reset" (a full reset, RIS). The label line
/// and the tab follow every change. A change into blocked, error or done
/// marks a tab that is not showing and, unless the user is looking at the
/// pane's tab, goes to the desktop.
#[tauri::command]
async fn pane_status(app: AppHandle, webview: Webview, what: String, data: String) -> Result<(), String> {
    let id = pane_id(&webview)?;
    if !app.state::<config::Config>().program_status {
        return Ok(());
    }
    let (showing, asks) = {
        let shared = app.state::<Shared>();
        let mut inner = shared.0.lock().unwrap();
        if !matches!(inner.find(id), Some(Pane::Terminal { .. })) {
            return Ok(());
        }
        let before = inner.shown(id).cloned();
        let records = inner.status.entry(id).or_default();
        match what.as_str() {
            "7501" => match status::parse_7501(&data) {
                Some(report) => records.apply(report),
                None => return Ok(()),
            },
            "9" => match status::parse_9_4(&data) {
                Some(status) => records.progress(status),
                None => return Ok(()),
            },
            "prompt" => records.prompt(),
            "typed" => records.typed(),
            "reset" => *records = status::Records::default(),
            _ => return Ok(()),
        }
        let after = inner.shown(id).cloned();
        if before == after {
            return Ok(());
        }
        let asks = after
            .filter(|a| a.state.asks() && before.map(|b| (b.state, b.kind)) != Some((a.state, a.kind)));
        let showing = inner.place(id).is_some_and(|(win, tab)| inner.cur(&win) == tab);
        if asks.is_some() && !showing {
            inner.marks.insert(id);
        }
        (showing, asks)
    };
    emit_status(&app, id);
    emit_tabs(&app);
    let Some(status) = asks else { return Ok(()) };
    if showing && webview.window().is_focused().unwrap_or(false) {
        return Ok(());
    }
    let place = {
        let shared = app.state::<Shared>();
        let mut inner = shared.0.lock().unwrap();
        let now = Instant::now();
        if inner.notified.get(&id).is_some_and(|t| now.duration_since(*t) < NOTIFY_EVERY) {
            return Ok(());
        }
        inner.notified.insert(id, now);
        match inner.find(id) {
            // (which pane it comes from is ours to say, not the program's)
            Some(Pane::Terminal { host, session }) => format!("{host} · {session}"),
            _ => return Ok(()),
        }
    };
    desktop_notify(&format!("{place}: {}", status.word()), &status.text);
    Ok(())
}

/// Go to the next pane that needs the user: blocked ones first, then failed
/// ones, then finished ones not seen yet, then bells and notifications; in
/// every tab of every window open here; after the last, the first again.
fn next_attention(app: &AppHandle, os: &str) {
    let target = {
        let shared = app.state::<Shared>();
        let mut inner = shared.0.lock().unwrap();
        let needs = inner.needs();
        let here = inner.win_of_os(os).and_then(|win| inner.current(&win).map(|t| t.focus));
        // where we are in the round: where the last call went if the focus
        // is still there (seen, it may have left the list), else the focused pane's own place
        let at = inner
            .last_need
            .filter(|n| Some(n.0) == here)
            .or_else(|| needs.iter().find(|n| Some(n.0) == here).copied());
        let Some(next) = status::next_need(&needs, at) else { return };
        inner.last_need = Some(next);
        let Some(there) = inner.show_pane(next.0).and_then(|win| inner.os_of_win(&win)) else { return };
        there
    };
    sync(app, Focus::Os(&target));
    if target != os {
        raise(app, &target);
    }
}

#[cfg(target_os = "linux")]
fn desktop_notify(summary: &str, body: &str) {
    let _ = std::process::Command::new("notify-send")
        .args(["--app-name=teleportty", "--", summary, body])
        .stdin(std::process::Stdio::null())
        .spawn()
        .map(|mut child| std::thread::spawn(move || child.wait()));
}

#[cfg(not(target_os = "linux"))]
fn desktop_notify(_summary: &str, _body: &str) {
    // TODO: per-platform notification
}

/// A program set the pane's title (OSC 0 / 2); empty: back to the session name.
#[tauri::command]
fn pane_title(app: AppHandle, webview: Webview, state: State<Shared>, title: String) -> Result<(), String> {
    let id = pane_id(&webview)?;
    let title: String = title.chars().filter(|c| !c.is_control()).take(200).collect();
    {
        let mut inner = state.0.lock().unwrap();
        if title.trim().is_empty() {
            inner.titles.remove(&id);
        } else {
            inner.titles.insert(id, title.trim().to_string());
        }
    }
    emit_tabs(&app);
    Ok(())
}

/// What a terminal pane shows about itself.
#[derive(Serialize)]
struct PaneInfo {
    host: String,
    session: String,
}

#[tauri::command]
fn pane_info(webview: Webview, state: State<Shared>) -> Result<PaneInfo, String> {
    let id = pane_id(&webview)?;
    match state.0.lock().unwrap().find(id) {
        Some(Pane::Terminal { host, session }) => {
            Ok(PaneInfo { host: host.clone(), session: session.clone() })
        }
        _ => Err("not a terminal pane".into()),
    }
}

#[tauri::command]
fn get_tabs(webview: Webview, state: State<Shared>) -> TabsPayload {
    tabs_payload(&state.0.lock().unwrap(), &os_of(&webview))
}

/// The pane next to `from` in a direction: overlapping on the other axis, nearest first.
fn neighbour(rects: &[(u32, Rect)], from: u32, dir: &str) -> Option<u32> {
    let cur = rects.iter().find(|(i, _)| *i == from)?.1;
    let overlap = |a0: f64, a1: f64, b0: f64, b1: f64| a1.min(b1) - a0.max(b0);
    rects
        .iter()
        .filter(|(i, _)| *i != from)
        .filter_map(|(i, r)| {
            let (dist, ov) = match dir {
                "left" => (cur.x - (r.x + r.w), overlap(cur.y, cur.y + cur.h, r.y, r.y + r.h)),
                "right" => (r.x - (cur.x + cur.w), overlap(cur.y, cur.y + cur.h, r.y, r.y + r.h)),
                "up" => (cur.y - (r.y + r.h), overlap(cur.x, cur.x + cur.w, r.x, r.x + r.w)),
                "down" => (r.y - (cur.y + cur.h), overlap(cur.x, cur.x + cur.w, r.x, r.x + r.w)),
                _ => return None,
            };
            (dist >= -1.0 && ov > 0.0).then_some((*i, dist, ov))
        })
        .min_by(|a, b| a.1.total_cmp(&b.1).then(b.2.total_cmp(&a.2)))
        .map(|(i, _, _)| i)
}

/// The app's keyboard shortcuts (Ghostty's Linux defaults): key -> action.
/// The window takes these before any webview sees them, so they work the
/// same whatever pane has the focus (a terminal, a site, the dashboard).
/// Key names: ctrl+ alt+ shift+ (in this order) then KeyX / DigitN / a name.
// The shortcuts are in config.rs (defaults + the user's config file).

/// Name of a key press as used in SHORTCUTS (None: not a key we name).
#[cfg(target_os = "linux")]
fn key_combo(event: &gtk::gdk::EventKey) -> Option<String> {
    use gtk::gdk::ModifierType as Mod;
    let key = event.keyval();
    let name = match key.name()?.as_str() {
        "Page_Down" | "KP_Page_Down" => "PageDown".to_string(),
        "Page_Up" | "KP_Page_Up" => "PageUp".to_string(),
        "Tab" | "ISO_Left_Tab" => "Tab".to_string(),
        "Left" => "ArrowLeft".to_string(),
        "Right" => "ArrowRight".to_string(),
        "Up" => "ArrowUp".to_string(),
        "Down" => "ArrowDown".to_string(),
        f if f.len() >= 2 && f.starts_with('F') && f[1..].parse::<u8>().is_ok() => f.to_string(),
        _ => match key.to_unicode() {
            Some(c) if c.is_ascii_alphabetic() => format!("Key{}", c.to_ascii_uppercase()),
            Some(c) if c.is_ascii_digit() => format!("Digit{c}"),
            _ => return None,
        },
    };
    let state = event.state();
    let mut combo = String::new();
    for (mask, text) in
        [(Mod::CONTROL_MASK, "ctrl+"), (Mod::MOD1_MASK, "alt+"), (Mod::SHIFT_MASK, "shift+")]
    {
        if state.contains(mask) {
            combo.push_str(text);
        }
    }
    Some(combo + &name)
}

/// Let the window handle the app's shortcuts before the focused webview.
/// Every OS window has its own handler: the action goes to that window.
#[cfg(target_os = "linux")]
fn grab_shortcuts(app: &AppHandle, window: &tauri::Window) {
    use gtk::prelude::*;
    let Ok(gtk_window) = window.gtk_window() else { return };
    let keys = app.state::<config::Config>().keys.clone();
    let app = app.clone();
    let os = window.label().to_string();
    gtk_window.connect_key_press_event(move |_, event| {
        let hit = key_combo(event)
            .and_then(|combo| keys.iter().find(|(key, _, _)| *key == combo).cloned());
        match hit {
            Some((_, name, arg)) => {
                // not on the main thread: an action may wait for ssh
                let (app, os) = (app.clone(), os.clone());
                std::thread::spawn(move || {
                    let _ = do_action(app, os, name.to_string(), arg.to_string());
                });
                gtk::glib::Propagation::Stop
            }
            None => gtk::glib::Propagation::Proceed,
        }
    });
}

#[cfg(not(target_os = "linux"))]
fn grab_shortcuts(_app: &AppHandle, _window: &tauri::Window) {
    // TODO: per-platform hook (macOS: menu accelerators / event monitor; Windows: WebView2 accelerator keys)
}

/// Actions from the tab bar (clicks) and the palette, for the OS window they are in.
#[tauri::command]
async fn action(app: AppHandle, webview: Webview, name: String, arg: String) -> Result<(), String> {
    do_action(app, os_of(&webview), name, arg)
}

/// Run action `name` in OS window `os`.
fn do_action(app: AppHandle, os: String, name: String, arg: String) -> Result<(), String> {
    let (win, palette) = {
        let shared = app.state::<Shared>();
        let inner = shared.0.lock().unwrap();
        match inner.os.get(&os) {
            Some(o) => (o.win.clone(), o.palette),
            None => return Ok(()),
        }
    };
    let Some(win) = win else {
        // the window list: it has its own keys; only leaving is an action here
        match name.as_str() {
            "quit" => quit(&app),
            "close_window" => close_window(&app, &os),
            _ => {}
        }
        return Ok(());
    };
    match name.as_str() {
        "palette" => {
            palette_set(&app, &os, !palette, "");
            return Ok(());
        }
        // these go on in the palette (a list to pick from, a name to type, a confirmation)
        "open_window" | "new_window" | "rename_window" | "delete_window" => {
            palette_set(&app, &os, true, &name);
            return Ok(());
        }
        "move_tab" if arg != "new" => {
            palette_set(&app, &os, true, "move_tab");
            return Ok(());
        }
        _ => {}
    }
    palette_set(&app, &os, false, "");
    match name.as_str() {
        // the update (update.rs): only ever started by the user
        "update_install" => return Ok(update::install(&app)),
        "update_restart" => return Ok(update::restart(&app)),
        "quit" => return Ok(quit(&app)),
        "close_window" => return Ok(close_window(&app, &os)),
        "move_tab" => return move_tab(&app, &os, ""),
        "next_attention" => return Ok(next_attention(&app, &os)),
        "reconnect" => {
            // the host of the focused pane; from a local pane or a site: every host
            let host = {
                let shared = app.state::<Shared>();
                let mut inner = shared.0.lock().unwrap();
                let focus = inner.current(&win).map(|t| t.focus);
                Some(inner.host_of(focus)).filter(|h| *h != local_host())
            };
            return Ok(reconnect_now(&app, host.as_deref()));
        }
        _ => {}
    }
    let size = window_size(&app, &os).unwrap_or(DEFAULT_SIZE);
    let mut kill: Vec<PtyHandle> = Vec::new();
    let mut doomed: Vec<(String, String)> = Vec::new();
    // A new pane goes to the host of the focused one; ask that host for its
    // session names before taking the lock (it may be a slow ssh call).
    let (host, sessions) = if name == "new_tab" || name == "new_split" {
        let host = {
            let shared = app.state::<Shared>();
            let mut inner = shared.0.lock().unwrap();
            let focus = inner.current(&win).map(|t| t.focus);
            // a new tab starts on this machine; a split stays on its host
            if name == "new_tab" { local_host() } else { inner.host_of(focus) }
        };
        let sessions = zmx_sessions(&host);
        (host, sessions)
    } else {
        (String::new(), HashMap::new())
    };
    {
        let shared = app.state::<Shared>();
        let mut inner = shared.0.lock().unwrap();
        let n = inner.win(&win).map_or(0, |w| w.tabs.len());
        let cur = inner.cur(&win);
        let focus = inner.current(&win).map(|t| t.focus);
        // a new tab at the end of the window, shown
        let push = |inner: &mut Inner, tab: Tab| {
            if let Some(w) = inner.win_mut(&win) {
                w.tabs.push(tab);
                let last = w.tabs.len() - 1;
                inner.set_cur(&win, last);
                inner.touch(&win);
            }
        };
        match name.as_str() {
            "new_tab" if n > 0 => {
                let leaf = inner.new_terminal(focus, &host, &sessions);
                let id = leaf.first_leaf();
                push(&mut inner, Tab { layout: leaf, focus: id });
            }
            "dashboard" if n > 0 => {
                let id = inner.next_id;
                inner.next_id += 1;
                push(&mut inner, Tab { layout: Node::Leaf { pane: Pane::Dashboard, id }, focus: id });
            }
            "new_split" => {
                let dir = if arg == "down" { Dir::Vertical } else { Dir::Horizontal };
                let leaf = inner.new_terminal(focus, &host, &sessions);
                let id = leaf.first_leaf();
                let done = match (focus, inner.current(&win)) {
                    (Some(f), Some(t)) => {
                        let done = t.layout.split(f, dir, &leaf);
                        if done {
                            t.focus = id;
                        }
                        done
                    }
                    _ => false,
                };
                if done {
                    inner.touch(&win);
                }
            }
            "close_tab" if n > 0 => {
                // closing a tab ends its sessions (arg: tab number, default the current one).
                // The last tab of a window takes the window with it (`prune`).
                let idx = arg.parse::<usize>().ok().filter(|i| (1..=n).contains(i)).map_or(cur, |i| i - 1);
                let mut gone = Vec::new();
                if let Some(tab) = inner.take_tab(&win, idx) {
                    tab.layout.leaves(&mut gone);
                }
                for (id, pane) in gone {
                    kill.extend(inner.ptys.remove(&id));
                    inner.forget_pane(id);
                    if let Pane::Terminal { host, session } = pane {
                        doomed.push((host, session));
                    }
                }
            }
            "next_tab" if n > 0 => inner.set_cur(&win, (cur + 1) % n),
            "previous_tab" if n > 0 => inner.set_cur(&win, (cur + n - 1) % n),
            "last_tab" if n > 0 => inner.set_cur(&win, n - 1),
            "goto_tab" => {
                if let Some(i) = arg.parse::<usize>().ok().filter(|i| (1..=n).contains(i)) {
                    inner.set_cur(&win, i - 1);
                }
            }
            "goto_split" => {
                let mut rects = Vec::new();
                if let Some(t) = inner.current(&win) {
                    t.layout.rects(pane_area(size), &mut rects);
                    if let Some(to) = neighbour(&rects, t.focus, &arg) {
                        t.focus = to;
                    }
                }
            }
            _ => {}
        }
    }
    // before `sync`: it ends the app when this was the last tab of the last window
    for mut p in kill {
        let _ = p.killer.kill();
    }
    for (host, session) in &doomed {
        zmx_kill(host, session);
    }
    sync(&app, Focus::Os(&os));
    Ok(())
}

// ---------------------------------------------------------------- windows of the workspace

/// A row of the window list.
#[derive(Serialize)]
struct WinRow {
    id: String,
    name: String,
    tabs: usize,
    /// terminal panes (= sessions) in it
    sessions: usize,
    /// the machines its terminals are on
    hosts: Vec<String>,
    /// unix time it was last used on this machine; 0: never
    last_used: u64,
    /// open on this machine (in this teleportty)
    open: bool,
    /// it is the window the list was asked from
    here: bool,
}

#[derive(Serialize)]
struct WinList {
    workspace: String,
    uuid: String,
    shared: bool,
    /// this machine
    local: String,
    /// one line to show above the list, or empty
    note: String,
    /// the name a new window gets when none is typed
    next_name: String,
    rows: Vec<WinRow>,
}

/// The windows of the workspace, for the start list and the palette.
#[tauri::command]
fn win_list(webview: Webview, state: State<Shared>) -> WinList {
    let inner = state.0.lock().unwrap();
    let here = inner.win_of_os(&os_of(&webview));
    let rows = inner
        .ws
        .windows
        .iter()
        .map(|w| {
            let mut leaves = Vec::new();
            w.tabs.iter().for_each(|t| t.layout.leaves(&mut leaves));
            let mut hosts: Vec<String> = Vec::new();
            for (_, pane) in &leaves {
                if let Pane::Terminal { host, .. } = pane {
                    if !hosts.contains(host) {
                        hosts.push(host.clone());
                    }
                }
            }
            WinRow {
                id: w.id.clone(),
                name: w.name.clone(),
                tabs: w.tabs.len(),
                sessions: leaves.iter().filter(|(_, p)| matches!(p, Pane::Terminal { .. })).count(),
                hosts,
                last_used: inner.local.windows.get(&w.id).map_or(0, |l| l.last_used),
                open: inner.os_of_win(&w.id).is_some(),
                here: here.as_deref() == Some(w.id.as_str()),
            }
        })
        .collect();
    WinList {
        workspace: inner.ws.name.clone(),
        uuid: inner.uuid.clone(),
        shared: inner.local.shared,
        local: local_host(),
        note: inner.note.clone(),
        next_name: inner.default_name(),
        rows,
    }
}

/// Open window `id`: from the window list, the list turns into it; from a
/// window (the palette), it opens in a new OS window. One that is open
/// already is brought to the front instead.
#[tauri::command]
async fn win_open(app: AppHandle, webview: Webview, id: String) -> Result<(), String> {
    let os = os_of(&webview);
    let target = {
        let shared = app.state::<Shared>();
        let mut inner = shared.0.lock().unwrap();
        if inner.win(&id).is_none() {
            return Err("this window no longer exists".into());
        }
        inner.note.clear();
        inner.show_window(&os, &id)
    };
    palette_set(&app, &os, false, "");
    sync(&app, Focus::Os(&target));
    raise(&app, &target);
    Ok(())
}

/// A new window named `name` (empty: "Window N") with one terminal on this
/// machine; opened like `win_open` does.
#[tauri::command]
async fn win_new(app: AppHandle, webview: Webview, name: String) -> Result<(), String> {
    let os = os_of(&webview);
    let host = local_host();
    let sessions = zmx_sessions(&host);
    let target = {
        let shared = app.state::<Shared>();
        let mut inner = shared.0.lock().unwrap();
        let leaf = inner.new_terminal(None, &host, &sessions);
        let focus = leaf.first_leaf();
        let id = inner.add_window(&name, vec![Tab { layout: leaf, focus }]);
        inner.note.clear();
        inner.show_window(&os, &id)
    };
    palette_set(&app, &os, false, "");
    sync(&app, Focus::Os(&target));
    raise(&app, &target);
    Ok(())
}

/// Rename the window the palette was opened in (on every machine).
#[tauri::command]
async fn win_rename(app: AppHandle, webview: Webview, name: String) -> Result<(), String> {
    let os = os_of(&webview);
    let name = clean_name(&name);
    if name.is_empty() {
        return Err("enter a name".into());
    }
    {
        let shared = app.state::<Shared>();
        let mut inner = shared.0.lock().unwrap();
        let Some(win) = inner.win_of_os(&os) else { return Err("no window here".into()) };
        if let Some(w) = inner.win_mut(&win) {
            w.name = name;
        }
        inner.touch(&win);
        inner.touch_index(); // the index lists the names
    }
    palette_set(&app, &os, false, "");
    sync(&app, Focus::Os(&os));
    Ok(())
}

/// Delete the window the palette was opened in: it leaves the workspace (on
/// every machine) and its sessions are ended. The palette asks first.
#[tauri::command]
async fn win_delete(app: AppHandle, webview: Webview) -> Result<(), String> {
    let os = os_of(&webview);
    let (gone, kill) = {
        let shared = app.state::<Shared>();
        let mut inner = shared.0.lock().unwrap();
        let Some(win) = inner.win_of_os(&os) else { return Err("no window here".into()) };
        let gone = inner.delete_window(&win);
        let kill: Vec<PtyHandle> = gone.iter().filter_map(|(id, _)| inner.ptys.remove(id)).collect();
        (gone, kill)
    };
    // before `sync`: it ends the app when this was the last open window
    for mut p in kill {
        let _ = p.killer.kill();
    }
    for (_, pane) in gone {
        if let Pane::Terminal { host, session } = pane {
            zmx_kill(&host, &session);
        }
    }
    sync(&app, Focus::No);
    Ok(())
}

/// Move the current tab of OS window `os` to window `target` (empty: to a
/// new window). The sessions keep running; the panes are made again in the
/// other window, which is opened if it is closed here.
fn move_tab(app: &AppHandle, os: &str, target: &str) -> Result<(), String> {
    let dest_os = {
        let shared = app.state::<Shared>();
        let mut inner = shared.0.lock().unwrap();
        let Some(win) = inner.win_of_os(os) else { return Err("no window here".into()) };
        if target == win {
            return Err("the tab is in this window already".into());
        }
        if !target.is_empty() && inner.win(target).is_none() {
            return Err("this window no longer exists".into());
        }
        let cur = inner.cur(&win);
        let Some(mut tab) = inner.take_tab(&win, cur) else { return Err("no tab to move".into()) };
        // new pane ids: new webviews, in the other OS window
        let mut old = Vec::new();
        tab.layout.leaves(&mut old);
        let focus_pos = old.iter().position(|(id, _)| *id == tab.focus).unwrap_or(0);
        let mut next = inner.next_id;
        tab.layout.assign_ids(&mut next);
        inner.next_id = next;
        let mut new = Vec::new();
        tab.layout.leaves(&mut new);
        tab.focus = new.get(focus_pos).map_or(tab.layout.first_leaf(), |(id, _)| *id);
        for ((old_id, _), (new_id, _)) in old.iter().zip(&new) {
            // the program's title goes with the pane
            if let Some(title) = inner.titles.remove(old_id) {
                inner.titles.insert(*new_id, title);
            }
            inner.forget_pane(*old_id);
        }
        let dest = if target.is_empty() {
            inner.add_window("", vec![tab])
        } else {
            if let Some(w) = inner.win_mut(target) {
                w.tabs.push(tab);
                let last = w.tabs.len() - 1;
                inner.set_cur(target, last);
            }
            inner.touch(target);
            target.to_string()
        };
        match inner.os_of_win(&dest) {
            Some(there) => there,
            None => inner.open_os(Some(dest)),
        }
    };
    palette_set(app, os, false, "");
    sync(app, Focus::Os(&dest_os));
    raise(app, &dest_os);
    Ok(())
}

/// From the palette: move the current tab to window `target` (empty: a new one).
#[tauri::command]
async fn tab_move(app: AppHandle, webview: Webview, target: String) -> Result<(), String> {
    move_tab(&app, &os_of(&webview), &target)
}

// ---------------------------------------------------------------- dashboard

#[derive(Serialize)]
struct DashInfo {
    local: String,
    /// this machine first, then every other host the workspace knows
    hosts: Vec<String>,
    /// (host, session, name of the window) of the terminal panes in any
    /// window of the workspace
    open: Vec<(String, String, String)>,
    /// (host, session, status word, group) of the terminal panes in the
    /// windows open here whose program says something or that asked for
    /// attention. Group: 0 blocked, 1 error, 2 done and not seen, 3 a bell
    /// or a notification (these four need the user), 9 the others.
    status: Vec<(String, String, String, u8)>,
}

#[tauri::command]
fn dash_info(state: State<Shared>) -> DashInfo {
    let inner = state.0.lock().unwrap();
    let local = local_host();
    let mut hosts = vec![local.clone()];
    let mut open = Vec::new();
    for w in &inner.ws.windows {
        let mut leaves = Vec::new();
        w.tabs.iter().for_each(|t| t.layout.leaves(&mut leaves));
        for (_, pane) in leaves {
            if let Pane::Terminal { host, session } = pane {
                if !hosts.contains(&host) {
                    hosts.push(host.clone());
                }
                open.push((host, session, w.name.clone()));
            }
        }
    }
    for h in &inner.ws.hosts {
        if !hosts.contains(h) {
            hosts.push(h.clone());
        }
    }
    let mut status = Vec::new();
    for win in inner.os.values().filter_map(|o| o.win.as_deref()) {
        for (id, pane) in inner.win_leaves(win) {
            let Pane::Terminal { host, session } = pane else { continue };
            let shown = inner.shown(id);
            let group = status::need_group(shown, inner.marks.contains(&id));
            let word = match (shown.map(|s| s.word()).filter(|w| !w.is_empty()), group) {
                (Some(word), _) => word,
                (None, Some(_)) => "asked for attention".to_string(),
                (None, None) => continue,
            };
            status.push((host, session, word, group.unwrap_or(9)));
        }
    }
    status.sort_by_key(|s| s.3);
    DashInfo { local, hosts, open, status }
}

/// The zmx sessions running on a host (may take a few seconds over ssh).
#[tauri::command]
async fn dash_sessions(host: String) -> Result<Vec<(String, Session)>, String> {
    let mut list: Vec<(String, Session)> =
        zmx_list(&host).ok_or("could not get the list")?.into_iter().collect();
    list.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(list)
}

/// End a session from the session list; panes showing it (in any window) go away.
#[tauri::command]
async fn dash_kill(app: AppHandle, host: String, session: String) -> Result<(), String> {
    if (host != local_host() && !host_ok(&host)) || !session_ok(&session) {
        return Err("name not accepted".into());
    }
    let target = Pane::Terminal { host: host.clone(), session: session.clone() };
    let (kill, removed): (Vec<PtyHandle>, bool) = {
        let shared = app.state::<Shared>();
        let mut inner = shared.0.lock().unwrap();
        let ids: Vec<u32> =
            inner.all_leaves().into_iter().filter(|(_, p)| *p == target).map(|(i, _)| i).collect();
        let mut kill = Vec::new();
        for id in &ids {
            kill.extend(inner.ptys.remove(id));
            inner.remove_pane(*id);
        }
        (kill, !ids.is_empty())
    };
    for mut p in kill {
        let _ = p.killer.kill();
    }
    zmx_kill(&host, &session);
    if removed {
        sync(&app, Focus::No);
    }
    Ok(())
}

/// What a request to open something comes down to.
struct Pick {
    /// the pane to open; None with `sessions` set: a new session on `host`
    want: Option<Pane>,
    /// the sessions on `host`, fetched when a new name has to be chosen
    sessions: Option<HashMap<String, Session>>,
    host: String,
    local: String,
}

/// Check and resolve a request: kind "terminal" (session `session` on
/// `host`; empty session: a new one), "url" (a site) or "close" (nothing).
fn pick(kind: &str, host: &str, session: &str, url: &str) -> Result<Pick, String> {
    let local = local_host();
    let host = match host.trim() {
        "" | "localhost" => local.clone(),
        h => h.to_string(),
    };
    let session = session.trim().to_string();
    // what to open; None = just close the dashboard
    let mut want: Option<Pane> = None;
    let mut sessions = None;
    match kind {
        "close" => {}
        "url" => {
            let text = url.trim();
            let text =
                if text.contains("://") { text.to_string() } else { format!("https://{text}") };
            let parsed: tauri::Url = text.parse().map_err(|_| "cannot read the URL")?;
            if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
                return Err("enter an http or https URL".into());
            }
            want = Some(Pane::Site { url: parsed.to_string() });
        }
        "terminal" => {
            if host != local && !host_ok(&host) {
                return Err(format!("host name not accepted: {host}"));
            }
            if session.is_empty() {
                // a new session: needs the names in use there
                sessions = Some(zmx_list(&host).ok_or(format!("cannot connect to {host}"))?);
            } else if !session_ok(&session) {
                return Err(format!("session name not accepted: {session}"));
            } else {
                want = Some(Pane::Terminal { host: host.clone(), session });
            }
        }
        _ => return Err("unknown kind".into()),
    }
    Ok(Pick { want, sessions, host, local })
}

/// Another machine the workspace is used with from now on.
fn note_host(inner: &mut Inner, kind: &str, host: &str, local: &str) {
    if kind == "terminal" && host != local && !inner.ws.hosts.iter().any(|h| h == host) {
        inner.ws.hosts.push(host.to_string());
        inner.touch_index();
    }
}

/// From the palette: open a session or a site in a new tab ("tab") or next
/// to the focused pane ("right" / "down") of the window the palette is in.
/// What is in the workspace already is not opened twice: we go to it, in
/// whatever window it is (that window is opened if it is closed here).
#[tauri::command]
async fn open_pane(
    app: AppHandle,
    webview: Webview,
    kind: String,
    host: String,
    session: String,
    url: String,
    place: String,
) -> Result<(), String> {
    let os = os_of(&webview);
    let Pick { mut want, sessions, host, local } = pick(&kind, &host, &session, &url)?;
    let target = {
        let shared = app.state::<Shared>();
        let mut inner = shared.0.lock().unwrap();
        let Some(win) = inner.win_of_os(&os) else { return Err("no window here".into()) };
        if let Some(sessions) = &sessions {
            if let Node::Leaf { pane, .. } = inner.new_terminal(None, &host, sessions) {
                want = Some(pane);
            }
        }
        let Some(pane) = want else { return Err("nothing to open".into()) };
        note_host(&mut inner, &kind, &host, &local);
        let existing = inner.all_leaves().into_iter().find(|(_, p)| *p == pane).map(|(i, _)| i);
        match existing.and_then(|there| inner.show_pane(there)) {
            Some(there) => inner.show_window(&os, &there),
            None => {
                let id = inner.next_id;
                inner.next_id += 1;
                let leaf = Node::Leaf { pane, id };
                let dir = match place.as_str() {
                    "right" => Some(Dir::Horizontal),
                    "down" => Some(Dir::Vertical),
                    _ => None,
                };
                let mut placed = false;
                if let (Some(dir), Some(t)) = (dir, inner.current(&win)) {
                    let focus = t.focus;
                    placed = t.layout.split(focus, dir, &leaf);
                    if placed {
                        t.focus = id;
                    }
                }
                if !placed {
                    if let Some(w) = inner.win_mut(&win) {
                        w.tabs.push(Tab { layout: leaf, focus: id });
                        let last = w.tabs.len() - 1;
                        inner.set_cur(&win, last);
                    }
                }
                inner.touch(&win);
                os.clone()
            }
        }
    };
    palette_set(&app, &os, false, "");
    sync(&app, Focus::Os(&target));
    if target != os {
        raise(&app, &target);
    }
    Ok(())
}

/// The dashboard pane that called this becomes what was picked:
///   kind "terminal": session `session` on `host` (empty session: a new one;
///                    already in the workspace: go to that pane instead)
///   kind "url":      a site
///   kind "close":    nothing
#[tauri::command]
async fn dash_open(
    app: AppHandle,
    webview: Webview,
    kind: String,
    host: String,
    session: String,
    url: String,
) -> Result<(), String> {
    let id = pane_id(&webview)?;
    let os = os_of(&webview);
    let Pick { mut want, sessions, host, local } = pick(&kind, &host, &session, &url)?;
    let target = {
        let shared = app.state::<Shared>();
        let mut inner = shared.0.lock().unwrap();
        if inner.find(id) != Some(&Pane::Dashboard) {
            return Err("not a dashboard pane".into());
        }
        if let Some(sessions) = &sessions {
            if let Node::Leaf { pane, .. } = inner.new_terminal(None, &host, sessions) {
                want = Some(pane);
            }
        }
        note_host(&mut inner, &kind, &host, &local);
        let existing = want
            .as_ref()
            .and_then(|w| inner.all_leaves().into_iter().find(|(_, p)| p == w))
            .map(|(i, _)| i);
        match (want, existing) {
            // already there: the dashboard goes away and we go to that pane
            (Some(_), Some(there)) => {
                inner.remove_pane(id);
                match inner.show_pane(there) {
                    Some(win) => inner.show_window(&os, &win),
                    None => os.clone(),
                }
            }
            (Some(pane), None) => {
                let new_id = inner.next_id;
                inner.next_id += 1;
                if let Some((win, tab)) = inner.place(id) {
                    if let Some(t) = inner.win_mut(&win).and_then(|w| w.tabs.get_mut(tab)) {
                        if t.layout.replace(id, &pane, new_id) && t.focus == id {
                            t.focus = new_id;
                        }
                    }
                    inner.forget_pane(id);
                    inner.touch(&win);
                }
                os.clone()
            }
            (None, _) => {
                inner.remove_pane(id);
                os.clone()
            }
        }
    };
    sync(&app, Focus::Os(&target));
    if target != os {
        raise(&app, &target);
    }
    Ok(())
}

// ---------------------------------------------------------------- main

fn usage() -> ! {
    eprintln!(
        "usage: teleportty [--new | --share | --open UUID] [--window NAME]\n       teleportty --list | --list-themes | --version"
    );
    std::process::exit(2);
}

/// Unix time as local "YYYY-MM-DD HH:MM".
#[cfg(target_os = "linux")]
fn time_text(t: u64) -> String {
    let secs = t as libc::time_t;
    // SAFETY: `tm` is plain data that localtime_r fills in; both pointers are valid for the call
    let tm = unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&secs, &mut tm);
        tm
    };
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min
    )
}

#[cfg(not(target_os = "linux"))]
fn time_text(t: u64) -> String {
    format!("@{t}")
}

/// `--list`: the workspaces on this machine, each with its windows.
fn list() {
    let current = last_uuid();
    let mut blocks = Vec::new();
    for entry in std::fs::read_dir(data_dir().join("workspaces")).into_iter().flatten().flatten() {
        let file = entry.file_name().to_string_lossy().to_string();
        let Some(uuid) = file.strip_suffix(".json") else { continue };
        let Some(ws) = read_ws(uuid) else { continue };
        let local = read_local(uuid);
        let mut block = format!(
            "{} {}  {:<12} {:<7} {} {}\n",
            if current.as_deref() == Some(uuid) { "*" } else { " " },
            uuid,
            ws.name,
            if local.shared { "shared" } else { "local" },
            ws.windows.len(),
            if ws.windows.len() == 1 { "window" } else { "windows" },
        );
        for w in &ws.windows {
            let mut leaves = Vec::new();
            w.tabs.iter().for_each(|t| t.layout.leaves(&mut leaves));
            let used = match local.windows.get(&w.id).map_or(0, |l| l.last_used) {
                0 => "never used here".to_string(),
                t => format!("used {}", time_text(t)),
            };
            block += &format!(
                "      {:<20} {} tabs, {} panes   {}   id {}\n",
                w.name,
                w.tabs.len(),
                leaves.len(),
                used,
                w.id
            );
        }
        blocks.push((uuid.to_string(), block));
    }
    blocks.sort();
    blocks.iter().for_each(|(_, b)| print!("{b}"));
}

/// The state the command line asks for: the workspace, and the OS windows
/// to start with (the window list unless told otherwise).
fn choose() -> Inner {
    enum Which {
        Last,
        New,
        Share,
        Open(uuid::Uuid),
    }
    let (mut which, mut picked) = (Which::Last, 0);
    let mut window: Option<String> = None;
    let mut restore = false;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--new" => (which, picked) = (Which::New, picked + 1),
            "--share" => (which, picked) = (Which::Share, picked + 1),
            "--open" => {
                let Some(Ok(id)) = args.next().map(|a| uuid::Uuid::parse_str(&a)) else { usage() };
                (which, picked) = (Which::Open(id), picked + 1);
            }
            "--window" => match args.next() {
                Some(name) => window = Some(name),
                None => usage(),
            },
            "--restore" => restore = true,
            "--list" => {
                list();
                std::process::exit(0);
            }
            _ => usage(),
        }
    }
    if picked > 1 {
        usage();
    }
    let saved = |uuid: String| {
        let (ws, local) = (read_ws(&uuid), read_local(&uuid));
        load(uuid, ws, local)
    };
    let fresh = || load(uuid::Uuid::new_v4().to_string(), None, Local::default());
    let mut inner = match which {
        Which::Last => last_uuid().map(saved).unwrap_or_else(fresh),
        Which::New => fresh(),
        Which::Share => {
            let mut inner = last_uuid().map(saved).unwrap_or_else(fresh);
            inner.local.shared = true;
            inner.unsaved = true;
            println!("{}", inner.uuid);
            inner
        }
        Which::Open(id) => {
            // the index and every window, before the list is shown: what the
            // relays hold is laid over what this machine has (if anything)
            let mut inner = saved(id.to_string());
            let known = read_ws(&inner.uuid).is_some();
            let found = tauri::async_runtime::block_on(share::fetch(id));
            let (index, windows): (Vec<_>, Vec<_>) =
                found.iter().partition(|(d, _)| d.as_str() == share::D_INDEX);
            let mut usable = false;
            for (d, json) in windows.into_iter().chain(index) {
                // (Less: older than ours, or not of this format)
                usable |= inner.merge(d, json) != Ordering::Less;
            }
            if !known && !usable {
                eprintln!("teleportty: workspace {id} not found on the relays");
                std::process::exit(1);
            }
            inner.local.shared = true;
            inner.unsaved = true;
            inner
        }
    };
    if restore {
        // after an update: the windows that were open
        let open: Vec<String> = inner
            .ws
            .windows
            .iter()
            .filter(|w| inner.local.windows.get(&w.id).is_some_and(|l| l.open))
            .map(|w| w.id.clone())
            .collect();
        for l in inner.local.windows.values_mut() {
            l.open = false;
        }
        for id in open {
            inner.open_os(Some(id));
        }
    } else {
        for l in inner.local.windows.values_mut() {
            l.open = false;
        }
        if let Some(name) = window {
            // several of that name: the one used last on this machine
            let hit = inner
                .ws
                .windows
                .iter()
                .filter(|w| w.name == name)
                .max_by_key(|w| inner.local.windows.get(&w.id).map_or(0, |l| l.last_used))
                .map(|w| w.id.clone());
            match hit {
                Some(id) => {
                    inner.open_os(Some(id));
                }
                None => inner.note = format!("No window named \"{}\".", clean_name(&name)),
            }
        }
    }
    if inner.os.is_empty() {
        inner.open_os(None);
    }
    inner
}

fn main() {
    // before anything is read or written
    if std::env::args().nth(1).as_deref() == Some("--version") {
        println!("teleportty {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    if std::env::args().nth(1).as_deref() == Some("--list-themes") {
        // the names [theme] name can take
        for name in theme::names(&theme::dirs()) {
            println!("{name}");
        }
        return;
    }
    // this executable as it is now (an update moves the file away later)
    let exe = tauri::utils::platform::current_exe().or_else(|_| std::env::current_exe()).unwrap_or_default();
    migrate_old_name();
    let inner = choose();
    write_file(&data_dir().join("current"), &inner.uuid);
    let mut share = None;
    let mut share_tx = None;
    if inner.local.shared {
        if let Ok(uuid) = uuid::Uuid::parse_str(&inner.uuid) {
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            share = Some((uuid, rx));
            share_tx = Some(tx);
        }
    }
    let config = config::load();
    let _ = BAR_H.set(config.bar_h);
    let _ = SSH.set((config.ssh_reconnect, config.ssh_keepalive));
    let update_check = config.update_check;
    let mut builder = tauri::Builder::default()
        .plugin(tauri_plugin_updater::Builder::new().build())
        .manage(Shared(Mutex::new(inner)))
        .manage(update::State::new(exe))
        .manage(config);
    if let Some(tx) = share_tx {
        builder = builder.manage(ShareTx(tx));
    }
    builder
        .invoke_handler(tauri::generate_handler![
            pty_start, pty_ack, pty_write, pty_resize, pane_link, link_retry, pane_focused, pane_state, get_tabs, action, refocus,
            dash_info, dash_sessions, dash_open, dash_kill, open_pane, palette_close, pane_info, pane_attention, pane_title,
            pane_status, palette_box,
            win_list, win_open, win_new, win_rename, win_delete, tab_move,
            update::get_update
        ])
        .setup(move |app| {
            software::install();
            // makes the OS windows the state asks for: the window list, or
            // the windows named by the command line
            sync(app.handle(), Focus::All);
            if let Some((uuid, rx)) = share.take() {
                tauri::async_runtime::spawn(share::run(app.handle().clone(), uuid, rx));
            }
            let (tx, rx) = std::sync::mpsc::channel();
            let _ = LINK_WAKE.set(tx);
            let handle = app.handle().clone();
            std::thread::spawn(move || link_run(handle, rx));
            update::start(app.handle(), update_check);
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("error while running teleportty");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waits_between_attempts() {
        let secs: Vec<u64> = (1..=9).map(|n| backoff(n).as_secs()).collect();
        assert_eq!(secs, [1, 2, 4, 8, 15, 30, 30, 30, 30]);
        assert_eq!(backoff(0).as_secs(), 1);
        assert_eq!(backoff(u32::MAX).as_secs(), 30);
    }

    #[test]
    fn ended_or_lost() {
        // a local pane has nothing to reconnect to, whatever the status
        assert_eq!(exit_kind(false, 0, false), Exit::Ended);
        assert_eq!(exit_kind(false, 255, false), Exit::Ended);
        assert_eq!(exit_kind(false, 1, true), Exit::Ended);
        // remote: zmx attach ended (session over, killed, detached)
        assert_eq!(exit_kind(true, 0, false), Exit::Ended);
        // ssh's own failure, or ssh killed
        assert_eq!(exit_kind(true, 255, false), Exit::Lost);
        assert_eq!(exit_kind(true, 1, true), Exit::Lost);
        assert_eq!(exit_kind(true, 0, true), Exit::Lost);
        // the remote command failed (zmx missing there, ...)
        assert_eq!(exit_kind(true, 127, false), Exit::Failed);
        assert_eq!(exit_kind(true, 1, false), Exit::Failed);
    }

    #[test]
    fn reason_is_the_last_line() {
        assert_eq!(reason_of(b"ssh: connect to host h port 22: Connection refused\r\n"), "ssh: connect to host h port 22: Connection refused");
        assert_eq!(reason_of(b"one\r\ntwo\x1b[0m\r\n\r\n"), "two[0m");
        assert_eq!(reason_of(b""), "");
    }

    #[test]
    fn flow_holds_the_reader_back() {
        let flow = Arc::new(Flow::new());
        // below the high mark: no waiting
        flow.sent(FLOW_HIGH);
        assert!(flow.wait(|| panic!("not asked")));
        // above it: until the page has brought it down to the low mark
        flow.sent(1);
        let page = {
            let flow = flow.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(50));
                flow.ack(FLOW_HIGH - FLOW_LOW); // (one byte short of the low mark)
                std::thread::sleep(Duration::from_millis(50));
                flow.ack(1);
            })
        };
        let start = Instant::now();
        assert!(flow.wait(|| true));
        assert!(start.elapsed() >= Duration::from_millis(90));
        assert_eq!(flow.state.lock().unwrap().in_flight, FLOW_LOW);
        page.join().unwrap();
        // more acknowledged than is in flight counts for nothing
        flow.ack(usize::MAX);
        assert_eq!(flow.state.lock().unwrap().in_flight, 0);
    }

    #[test]
    fn flow_lets_go_when_the_pane_is_gone() {
        let flow = Flow::new();
        flow.sent(FLOW_HIGH + 1);
        let start = Instant::now();
        assert!(!flow.wait(|| false));
        assert!(start.elapsed() < FLOW_STALL);
    }

    fn link(host: &str, now: Instant) -> Link {
        Link::new(host.into(), Out::new(Channel::new(|_| Ok(()))), 80, 24, now)
    }

    #[test]
    fn link_waits_grow_and_start_again() {
        let t0 = Instant::now();
        let mut l = link("h", t0);
        let mut waits = Vec::new();
        for _ in 0..8 {
            l.state = LinkState::Connecting;
            l.lost(String::new(), t0);
            waits.push(l.due.duration_since(t0).as_secs());
        }
        assert_eq!(waits, [1, 2, 4, 8, 15, 30, 30, 30]);
        // up, but not for long: the waits go on from where they were
        (l.state, l.since) = (LinkState::Up, t0);
        l.lost(String::new(), t0 + Duration::from_secs(3));
        assert_eq!(l.failures, 9);
        // a connection that held: from the beginning
        (l.state, l.since) = (LinkState::Up, t0);
        l.lost(String::new(), t0 + HELD);
        assert_eq!((l.failures, l.due), (1, t0 + HELD + Duration::from_secs(1)));
    }

    #[test]
    fn attempts_to_one_host_are_spread() {
        let t0 = Instant::now();
        let mut inner = load("u".into(), None, Local::default());
        for (id, host) in [(1, "a"), (2, "a"), (3, "b"), (4, "a")] {
            inner.links.insert(id, link(host, t0));
        }
        inner.links.get_mut(&4).unwrap().due = t0 + Duration::from_secs(8);
        assert_eq!(inner.take_due(t0), [1, 3]);
        assert_eq!(inner.next_due(t0), STAGGER);
        assert_eq!(inner.take_due(t0 + STAGGER / 2), [0u32; 0]);
        assert_eq!(inner.take_due(t0 + STAGGER), [2]);
        assert_eq!(inner.next_due(t0 + STAGGER), TICK);
        // "now": only the waiting ones of that host, with the waits reset
        inner.links.get_mut(&4).unwrap().failures = 4;
        assert_eq!(inner.hurry(Some("b"), t0), [0u32; 0]);
        assert_eq!(inner.hurry(Some("a"), t0 + TICK), [4]);
        assert_eq!(inner.links[&4].failures, 0);
        assert_eq!(inner.take_due(t0 + TICK), [4]);
    }
}
