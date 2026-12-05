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
mod theme;
mod update;

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::Mutex;

use base64::Engine;
use portable_pty::{native_pty_system, ChildKiller, CommandBuilder, MasterPty, PtySize};
use serde::{Deserialize, Serialize};
use tauri::ipc::Channel;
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
    /// working directory for panes that have not started yet
    cwd: HashMap<u32, String>,
    /// panes that rang the bell or sent a notification while their tab was not showing
    marks: HashSet<u32>,
    /// titles set by the programs in the panes (OSC 0 / 2); not saved
    titles: HashMap<u32, String>,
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
        c.args(["-o", "BatchMode=yes", "-o", "ConnectTimeout=5", "--", host]);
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
        c.args(["-o", "BatchMode=yes", "-o", "ConnectTimeout=5", "--", host]);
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
        cwd: HashMap::new(),
        marks: HashSet::new(),
        titles: HashMap::new(),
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
    /// ok (connected) | warn (not connected) | site (a page)
    state: &'static str,
    panes: usize,
    /// a pane of this tab rang or notified while the tab was not showing
    attention: bool,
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
            TabInfo {
                title: title(pane),
                note: inner.titles.get(&t.focus).cloned().unwrap_or_default(),
                attention: leaves.iter().any(|(id, _)| inner.marks.contains(id)),
                host: match pane {
                    Some(Pane::Terminal { host, .. }) if *host != local => host.clone(),
                    _ => String::new(),
                },
                state: match pane {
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

/// Show or hide the palette of OS window `os`, the launcher laid over the
/// panes. It is one webview that lives as long as the window. Webviews stack
/// in the order they were added, so showing it puts it back on top
/// (reparent). `mode`: what it opens with ("" the launcher itself;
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
    let (Some(palette), Some(window)) = (app.get_webview(&chrome(os, "palette")), app.get_window(os))
    else {
        return;
    };
    let (w, h) = window_size(app, os).unwrap_or(DEFAULT_SIZE);
    let _ = palette.reparent(&window);
    let _ = palette.set_position(LogicalPosition::new(0.0, 0.0));
    let _ = palette.set_size(LogicalSize::new(w, h));
}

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
    let origin = LogicalPosition::new(0.0, 0.0);
    let _ = window.add_child(page("frame", "frame.html"), origin, LogicalSize::new(w, bar_h()));
    if let Ok(palette) =
        window.add_child(page("palette", "palette.html").transparent(true), origin, LogicalSize::new(w, h))
    {
        let _ = palette.hide();
    }
    if !plan.bound {
        let _ = window.add_child(page("chooser", "windows.html"), origin, LogicalSize::new(w, h));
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
            let mut builder = WebviewBuilder::new(&lbl, url);
            if !matches!(pane, Pane::Site { .. }) {
                // our own pages get the user's colours and keys; sites get nothing
                builder = builder.initialization_script(&config.init_script);
            }
            let _ = window.add_child(builder, LogicalPosition::new(r.x, r.y), LogicalSize::new(r.w, r.h));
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

fn pty_size(cols: u16, rows: u16) -> PtySize {
    PtySize { rows: rows.max(1), cols: cols.max(1), pixel_width: 0, pixel_height: 0 }
}

#[tauri::command]
fn pty_start(
    app: AppHandle,
    webview: Webview,
    state: State<Shared>,
    on_data: Channel<String>,
    cols: u16,
    rows: u16,
) -> Result<(), String> {
    let id = pane_id(&webview)?;
    let (host, session, cwd, old) = {
        let mut inner = state.0.lock().unwrap();
        let (host, session) = match inner.find(id) {
            Some(Pane::Terminal { host, session }) => (host.clone(), session.clone()),
            _ => return Err("not a terminal pane".into()),
        };
        (host, session, inner.cwd.remove(&id), inner.ptys.remove(&id))
    };
    let remote = host != local_host();
    if remote && !host_ok(&host) {
        return Err(format!("host name not accepted: {host}"));
    }
    if let Some(mut old) = old {
        let _ = old.killer.kill(); // the page was reloaded
    }

    let pair = native_pty_system().openpty(pty_size(cols, rows)).map_err(|e| e.to_string())?;
    let command = app.state::<config::Config>().command.clone();
    let mut cmd;
    if remote {
        // Another machine: the system ssh runs `zmx attach` there. Name
        // lookup, keys and agent are ssh's business, not ours.
        let cd = cwd.map(|c| format!("cd {} 2>/dev/null; ", sh_quote(&c))).unwrap_or_default();
        cmd = CommandBuilder::new("ssh");
        cmd.args(["-t", "-o", "ConnectTimeout=10", "-o", "ServerAliveInterval=15"]);
        cmd.args(["-o", "ServerAliveCountMax=3", "--", &host]);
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
    let handle = PtyHandle {
        writer: pair.master.take_writer().map_err(|e| e.to_string())?,
        killer: child.clone_killer(),
        master: pair.master,
    };
    state.0.lock().unwrap().ptys.insert(id, handle);
    emit_tabs(&app);

    std::thread::spawn(move || {
        let b64 = base64::engine::general_purpose::STANDARD;
        let mut buf = [0u8; 65536];
        loop {
            match reader.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if on_data.send(b64.encode(&buf[..n])).is_err() {
                        break;
                    }
                }
            }
        }
        let code = child.wait().map(|s| s.exit_code()).unwrap_or(255);
        // Still registered: it ended by itself. If we killed the client (tab
        // closed, pane gone remotely), the entry is already gone.
        // The session ended (local, or remote with a clean exit): the pane
        // goes away. A remote connection that failed or broke: the pane
        // stays and offers to reconnect.
        let (registered, ended) = {
            let shared = app.state::<Shared>();
            let mut inner = shared.0.lock().unwrap();
            let registered = inner.ptys.remove(&id).is_some();
            let ended = registered && (!remote || code == 0);
            if ended {
                inner.remove_pane(id);
            }
            (registered, ended)
        };
        if ended {
            sync(&app, Focus::All);
        } else if registered {
            emit_tabs(&app);
            let _ = app.emit_to(
                format!("term-{id}"),
                "pty_exit",
                serde_json::json!({ "label": format!("term-{id}"), "code": code, "host": host }),
            );
        }
    });
    Ok(())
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
    if let Some(p) = state.0.lock().unwrap().ptys.get(&id) {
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
    DashInfo { local, hosts, open }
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
            pty_start, pty_write, pty_resize, pane_focused, pane_state, get_tabs, action, refocus,
            dash_info, dash_sessions, dash_open, dash_kill, open_pane, palette_close, pane_info, pane_attention, pane_title,
            win_list, win_open, win_new, win_rename, win_delete, tab_move,
            update::get_update
        ])
        .setup(move |app| {
            // makes the OS windows the state asks for: the window list, or
            // the windows named by the command line
            sync(app.handle(), Focus::All);
            if let Some((uuid, rx)) = share.take() {
                tauri::async_runtime::spawn(share::run(app.handle().clone(), uuid, rx));
            }
            update::start(app.handle(), update_check);
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("error while running teleportty");
}
