//! teleportty trial 3: workspace > tabs > splits > one webview per pane.
//!
//!   frame webview   the tab bar (top strip)
//!   term-<id>       a terminal pane: xterm.js attached to `zmx attach <session>`
//!   site-<id>       an arbitrary site (no access to the Rust side)
//!
//! A workspace (tabs, split trees, panes) has a UUID and is saved on every
//! change to $XDG_STATE_HOME/teleportty/workspaces/<UUID>.json (directory
//! override: TELEPORTTY_STATE_DIR). A shared workspace is also kept on Nostr
//! relays (see share.rs) and can be opened on another machine by its UUID.
//!
//!   teleportty               open the workspace used last (or a new one)
//!   teleportty --new         start a new workspace
//!   teleportty --share       share the workspace used last; prints its UUID
//!   teleportty --open UUID   open a shared workspace by UUID
//!   teleportty --list        list the workspaces on this machine
//!   teleportty --version     print the version

mod config;
mod share;
mod update;

use std::collections::{HashMap, HashSet};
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

const BAR_H: f64 = 40.0;
/// hairline between panes (the window background shows through)
const GAP: f64 = 1.0;
const SESSION_PREFIX: &str = "teleportty";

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

#[derive(Serialize, Deserialize, Clone)]
struct Workspace {
    version: u32,
    /// identity; for a shared workspace also the key to it (local only)
    #[serde(default)]
    uuid: String,
    /// kept on the relays too (local only)
    #[serde(default)]
    shared: bool,
    name: String,
    /// bumped on every structural change; the higher one wins
    #[serde(default)]
    revision: u64,
    /// unix time of that change; breaks ties between equal revisions
    #[serde(default)]
    updated_at: u64,
    /// other machines this workspace has been used with (offered in the dashboard)
    #[serde(default)]
    hosts: Vec<String>,
    /// which tab is shown (local only: each machine looks where it likes)
    #[serde(default)]
    current_tab: usize,
    tabs: Vec<Tab>,
}

struct PtyHandle {
    writer: Box<dyn Write + Send>,
    master: Box<dyn MasterPty + Send>,
    killer: Box<dyn ChildKiller + Send + Sync>,
}

struct Inner {
    ws: Workspace,
    next_id: u32,
    ptys: HashMap<u32, PtyHandle>,
    /// working directory for panes that have not started yet
    cwd: HashMap<u32, String>,
    /// the palette (launcher overlay) is showing
    palette: bool,
    /// panes that rang the bell or sent a notification while their tab was not showing
    marks: HashSet<u32>,
    /// titles set by the programs in the panes (OSC 0 / 2); not saved
    titles: HashMap<u32, String>,
}

struct Shared(Mutex<Inner>);

/// Wakes the sharing task after a local change.
struct ShareTx(tokio::sync::mpsc::UnboundedSender<()>);

/// What a `sync` is for.
#[derive(Clone, Copy, PartialEq)]
enum Change {
    /// nothing to save
    None,
    /// local view state (current tab): save
    View,
    /// the structure changed here: new revision, save, publish
    Local,
    /// a newer version came from the relays: save
    Remote,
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

fn ws_path(uuid: &str) -> PathBuf {
    state_dir().join("workspaces").join(format!("{uuid}.json"))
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
    let mut ws: Workspace = serde_json::from_str(&text).ok()?;
    ws.uuid = uuid.to_string();
    (!ws.tabs.is_empty()).then_some(ws)
}

/// UUID of the workspace used last. A trial-3 workspace.json is moved to
/// the new place first.
fn last_uuid() -> Option<String> {
    let dir = state_dir();
    let old = dir.join("workspace.json");
    if old.exists() && !dir.join("current").exists() {
        let uuid = uuid::Uuid::new_v4().to_string();
        if let Some(dest) = Some(ws_path(&uuid)) {
            let _ = std::fs::create_dir_all(dest.parent().unwrap());
            if std::fs::rename(&old, &dest).is_ok() {
                write_file(&dir.join("current"), &uuid);
            }
        }
    }
    let uuid = std::fs::read_to_string(dir.join("current")).ok()?.trim().to_string();
    uuid::Uuid::parse_str(&uuid).ok().map(|u| u.to_string())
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

impl Inner {
    fn all_leaves(&self) -> Vec<(u32, Pane)> {
        let mut out = Vec::new();
        self.ws.tabs.iter().for_each(|t| t.layout.leaves(&mut out));
        out
    }

    fn find(&self, id: u32) -> Option<&Pane> {
        self.ws.tabs.iter().find_map(|t| t.layout.find(id))
    }

    fn current(&mut self) -> Option<&mut Tab> {
        let i = self.ws.current_tab;
        self.ws.tabs.get_mut(i)
    }

    /// Host of pane `id` if it is a terminal, else this machine.
    fn host_of(&self, id: Option<u32>) -> String {
        match id.and_then(|i| self.find(i)) {
            Some(Pane::Terminal { host, .. }) => host.clone(),
            _ => local_host(),
        }
    }

    /// A new terminal pane on `host` next to `source`: a session name that
    /// is free there (`sessions` = what runs on that host), the source
    /// session's working directory.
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

    /// Drop pane `id` from the tree (its tab too when it was the last pane).
    fn remove_pane(&mut self, id: u32) {
        let tabs = std::mem::take(&mut self.ws.tabs);
        self.ws.tabs = tabs
            .into_iter()
            .filter_map(|mut t| {
                let layout = t.layout.remove(id)?;
                if t.focus == id {
                    t.focus = layout.first_leaf();
                }
                t.layout = layout;
                Some(t)
            })
            .collect();
        self.ws.current_tab = self.ws.current_tab.min(self.ws.tabs.len().saturating_sub(1));
    }
}

/// The state to start with: `ws`, else a new workspace with one terminal.
fn load(ws: Option<Workspace>) -> Inner {
    let mut inner = Inner {
        ws: ws.unwrap_or(Workspace {
            version: 1,
            uuid: uuid::Uuid::new_v4().to_string(),
            shared: false,
            name: "default".into(),
            revision: 0,
            updated_at: now(),
            hosts: vec![],
            current_tab: 0,
            tabs: vec![],
        }),
        next_id: 1,
        ptys: HashMap::new(),
        cwd: HashMap::new(),
        palette: false,
        marks: HashSet::new(),
        titles: HashMap::new(),
    };
    let mut next = inner.next_id;
    for t in &mut inner.ws.tabs {
        t.layout.assign_ids(&mut next);
        t.focus = t.layout.first_leaf();
    }
    inner.next_id = next;
    if inner.ws.tabs.is_empty() {
        let host = local_host();
        let leaf = inner.new_terminal(None, &host, &zmx_sessions(&host));
        let focus = leaf.first_leaf();
        inner.ws.tabs.push(Tab { layout: leaf, focus });
    }
    inner.ws.current_tab = inner.ws.current_tab.min(inner.ws.tabs.len() - 1);
    inner
}

/// What goes to the relays: the workspace without the local-only fields.
/// None unless it is shared.
fn shared_payload(app: &AppHandle) -> Option<(String, u64, u64)> {
    let shared = app.state::<Shared>();
    let inner = shared.0.lock().unwrap();
    if !inner.ws.shared || inner.ws.tabs.is_empty() {
        return None;
    }
    let mut v = serde_json::to_value(&inner.ws).ok()?;
    let map = v.as_object_mut()?;
    for key in ["uuid", "shared", "current_tab"] {
        map.remove(key);
    }
    Some((v.to_string(), inner.ws.revision, inner.ws.updated_at))
}

/// Take a version that came from the relays if it is newer than ours
/// (returns Greater then; Equal / Less: the remote one is the same / older).
/// Panes that are in both keep their webview and their connection.
fn apply_remote(app: &AppHandle, json: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let Ok(mut remote) = serde_json::from_str::<Workspace>(json) else { return Ordering::Less };
    if remote.tabs.is_empty() {
        return Ordering::Less;
    }
    let kill: Vec<PtyHandle> = {
        let shared = app.state::<Shared>();
        let mut inner = shared.0.lock().unwrap();
        let order = (remote.revision, remote.updated_at)
            .cmp(&(inner.ws.revision, inner.ws.updated_at));
        if order != Ordering::Greater {
            return order;
        }
        let mut old = inner.all_leaves();
        let mut next = inner.next_id;
        for (i, t) in remote.tabs.iter_mut().enumerate() {
            t.layout.adopt_ids(&mut old, &mut next);
            let kept = inner.ws.tabs.get(i).map(|o| o.focus);
            t.focus = kept
                .filter(|f| t.layout.find(*f).is_some())
                .unwrap_or_else(|| t.layout.first_leaf());
        }
        inner.next_id = next;
        remote.uuid = inner.ws.uuid.clone();
        remote.shared = true;
        remote.current_tab = inner.ws.current_tab.min(remote.tabs.len() - 1);
        eprintln!("teleportty: took revision {} from the relays", remote.revision);
        inner.ws = remote;
        // panes that are gone: drop their connection (the sessions stay)
        old.into_iter()
            .filter_map(|(id, _)| {
                inner.cwd.remove(&id);
                inner.ptys.remove(&id)
            })
            .collect()
    };
    for mut p in kill {
        let _ = p.killer.kill();
    }
    sync(app, true, Change::Remote);
    Ordering::Greater
}

fn window_size(app: &AppHandle) -> (f64, f64) {
    app.get_window("main")
        .and_then(|w| {
            let scale = w.scale_factor().ok()?;
            let s = w.inner_size().ok()?;
            Some((s.width as f64 / scale, s.height as f64 / scale))
        })
        .unwrap_or((1280.0, 720.0))
}

fn pane_area((w, h): (f64, f64)) -> Rect {
    Rect { x: 0.0, y: BAR_H, w, h: (h - BAR_H).max(1.0) }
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
    tabs: Vec<TabInfo>,
    current: usize,
    shared: bool,
}

fn tabs_payload(inner: &Inner) -> TabsPayload {
    let local = local_host();
    let tabs = inner
        .ws
        .tabs
        .iter()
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
    TabsPayload { tabs, current: inner.ws.current_tab, shared: inner.ws.shared }
}

/// The tab that is showing has been seen: drop its marks.
fn settle(inner: &mut Inner) {
    if inner.marks.is_empty() {
        return;
    }
    let mut seen = Vec::new();
    if let Some(t) = inner.current() {
        t.layout.leaves(&mut seen);
    }
    for (id, _) in seen {
        inner.marks.remove(&id);
    }
}

fn emit_tabs(app: &AppHandle) {
    let payload = tabs_payload(&app.state::<Shared>().0.lock().unwrap());
    let _ = app.emit_to("frame", "tabs", payload);
}

/// Label of the webview of the current tab's focused pane.
fn focused_label(app: &AppHandle) -> Option<String> {
    let shared = app.state::<Shared>();
    let mut inner = shared.0.lock().unwrap();
    inner.current().and_then(|t| t.layout.find(t.focus).map(|p| label(t.focus, p)))
}

/// Show or hide the palette, the launcher laid over the panes. It is one
/// webview that lives as long as the window. Webviews stack in the order
/// they were added, so showing it puts it back on top (reparent).
fn palette_set(app: &AppHandle, open: bool) {
    {
        let shared = app.state::<Shared>();
        let mut inner = shared.0.lock().unwrap();
        if inner.palette == open {
            return;
        }
        inner.palette = open;
    }
    let Some(palette) = app.get_webview("palette") else { return };
    if open {
        palette_raise(app);
        let _ = palette.show();
        let _ = palette.set_focus();
        let _ = app.emit_to("palette", "palette_open", ());
    } else {
        let _ = palette.hide();
        if let Some(wv) = focused_label(app).and_then(|l| app.get_webview(&l)) {
            let _ = wv.set_focus();
        }
    }
}

fn palette_raise(app: &AppHandle) {
    let (Some(palette), Some(window)) = (app.get_webview("palette"), app.get_window("main")) else {
        return;
    };
    let (w, h) = window_size(app);
    let _ = palette.reparent(&window);
    let _ = palette.set_position(LogicalPosition::new(0.0, 0.0));
    let _ = palette.set_size(LogicalSize::new(w, h));
}

/// Make the webviews match the model: create, place, show/hide, close; then
/// tell the tab bar and save. Never holds the state lock while talking to
/// the window system (the main thread may be waiting for that lock).
fn sync(app: &AppHandle, focus: bool, change: Change) {
    let size = window_size(app);
    let (all, placed, focus_id, payload, json, empty, uuid, publish, palette_open) = {
        let shared = app.state::<Shared>();
        let mut inner = shared.0.lock().unwrap();
        settle(&mut inner);
        if change == Change::Local {
            inner.ws.revision += 1;
            inner.ws.updated_at = now().max(inner.ws.updated_at + 1);
        }
        let mut placed = Vec::new();
        let mut focus_id = None;
        if let Some(t) = inner.current() {
            t.layout.rects(pane_area(size), &mut placed);
            focus_id = Some(t.focus);
        }
        (
            inner.all_leaves(),
            placed,
            focus_id,
            tabs_payload(&inner),
            serde_json::to_string_pretty(&inner.ws).unwrap_or_default(),
            inner.ws.tabs.is_empty(),
            inner.ws.uuid.clone(),
            change == Change::Local && inner.ws.shared,
            inner.palette,
        )
    };

    let path = ws_path(&uuid);
    if empty {
        // the last pane is gone: nothing to come back to
        let _ = std::fs::remove_file(&path);
        app.exit(0);
        return;
    }
    let Some(window) = app.get_window("main") else { return };
    let wanted: HashMap<String, (u32, Pane)> =
        all.into_iter().map(|(id, p)| (label(id, &p), (id, p))).collect();

    for (lbl, wv) in app.webviews() {
        let pane = ["term-", "site-", "dash-"].iter().any(|p| lbl.starts_with(p));
        if pane && !wanted.contains_key(&lbl) {
            let _ = wv.close();
        }
    }
    for (lbl, (id, pane)) in &wanted {
        if app.get_webview(lbl).is_none() {
            let url = match pane {
                Pane::Terminal { .. } => WebviewUrl::App("term.html".into()),
                Pane::Dashboard => WebviewUrl::App("dashboard.html".into()),
                Pane::Site { url } => match url.parse() {
                    Ok(u) => WebviewUrl::External(u),
                    Err(_) => WebviewUrl::App("term.html".into()),
                },
            };
            let r = placed.iter().find(|(i, _)| i == id).map(|(_, r)| *r).unwrap_or(pane_area(size));
            let mut builder = WebviewBuilder::new(lbl, url);
            if !matches!(pane, Pane::Site { .. }) {
                // our own pages get the user's colours and keys; sites get nothing
                builder = builder.initialization_script(&app.state::<config::Config>().init_script);
            }
            let _ = window.add_child(
                builder,
                LogicalPosition::new(r.x, r.y),
                LogicalSize::new(r.w, r.h),
            );
        }
    }
    if let Some(frame) = app.get_webview("frame") {
        let _ = frame.set_size(LogicalSize::new(size.0, BAR_H));
    }
    for (lbl, (id, _)) in &wanted {
        let Some(wv) = app.get_webview(lbl) else { continue };
        match placed.iter().find(|(i, _)| i == id) {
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
    if focus && !palette_open {
        if let Some(wv) = focus_id
            .and_then(|id| wanted.iter().find(|(_, (i, _))| *i == id))
            .and_then(|(lbl, _)| app.get_webview(lbl))
        {
            let _ = wv.set_focus();
        }
    }
    let _ = app.emit_to("frame", "tabs", payload);
    if palette_open {
        // panes may have been added above it, the window may have been resized
        palette_raise(app);
        if let Some(palette) = app.get_webview("palette") {
            let _ = palette.set_focus();
        }
    }
    if change != Change::None {
        write_file(&path, &(json + "\n"));
    }
    if publish {
        if let Some(tx) = app.try_state::<ShareTx>() {
            let _ = tx.0.send(());
        }
    }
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
            sync(&app, true, Change::Local);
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

#[tauri::command]
fn pane_focused(app: AppHandle, webview: Webview, state: State<Shared>) -> Result<(), String> {
    let id = pane_id(&webview)?;
    let payload = {
        let mut inner = state.0.lock().unwrap();
        if let Some(t) = inner.current() {
            if t.layout.find(id).is_some() {
                t.focus = id;
            }
        }
        settle(&mut inner);
        tabs_payload(&inner)
    };
    let _ = app.emit_to("frame", "tabs", payload);
    Ok(())
}

/// Give the keyboard focus back to where it belongs (the tab bar never
/// keeps it): the palette when it is open, else the current pane.
#[tauri::command]
async fn refocus(app: AppHandle) -> Result<(), String> {
    let palette = app.state::<Shared>().0.lock().unwrap().palette;
    let target = if palette { Some("palette".to_string()) } else { focused_label(&app) };
    if let Some(wv) = target.and_then(|l| app.get_webview(&l)) {
        let _ = wv.set_focus();
    }
    Ok(())
}

#[tauri::command]
async fn palette_close(app: AppHandle) -> Result<(), String> {
    palette_set(&app, false);
    Ok(())
}

/// A program in a pane wants attention: the bell (`kind` "bell") or a
/// notification (`kind` "notify": OSC 9 / OSC 777). A tab that is not showing
/// gets a mark; a notification also goes to the desktop unless the user is
/// looking at that pane's tab.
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
        let showing = inner.current().is_some_and(|t| t.layout.find(id).is_some());
        if !showing {
            inner.marks.insert(id);
        }
        (showing, place)
    };
    emit_tabs(&app);
    let looking = showing && app.get_window("main").and_then(|w| w.is_focused().ok()).unwrap_or(false);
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
fn get_tabs(state: State<Shared>) -> TabsPayload {
    tabs_payload(&state.0.lock().unwrap())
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
#[cfg(target_os = "linux")]
fn grab_shortcuts(app: &AppHandle, window: &tauri::Window) {
    use gtk::prelude::*;
    let Ok(gtk_window) = window.gtk_window() else { return };
    let keys = app.state::<config::Config>().keys.clone();
    let app = app.clone();
    gtk_window.connect_key_press_event(move |_, event| {
        let hit = key_combo(event)
            .and_then(|combo| keys.iter().find(|(key, _, _)| *key == combo).cloned());
        match hit {
            Some((_, name, arg)) => {
                // not on the main thread: an action may wait for ssh
                let app = app.clone();
                std::thread::spawn(move || {
                    let _ = do_action(app, name.to_string(), arg.to_string());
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

/// Actions from the tab bar (clicks).
#[tauri::command]
async fn action(app: AppHandle, name: String, arg: String) -> Result<(), String> {
    do_action(app, name, arg)
}

fn do_action(app: AppHandle, name: String, arg: String) -> Result<(), String> {
    if name == "palette" {
        let open = app.state::<Shared>().0.lock().unwrap().palette;
        palette_set(&app, !open);
        return Ok(());
    }
    palette_set(&app, false);
    // the update (update.rs): only ever started by the user
    match name.as_str() {
        "update_install" => return Ok(update::install(&app)),
        "update_restart" => return Ok(update::restart(&app)),
        _ => {}
    }
    let size = window_size(&app);
    let mut kill: Vec<PtyHandle> = Vec::new();
    let mut doomed: Vec<(String, String)> = Vec::new();
    // A new pane goes to the host of the focused one; ask that host for its
    // session names before taking the lock (it may be a slow ssh call).
    let (host, sessions) = if name == "new_tab" || name == "new_split" {
        let host = {
            let shared = app.state::<Shared>();
            let mut inner = shared.0.lock().unwrap();
            let focus = inner.current().map(|t| t.focus);
            // a new tab starts on this machine; a split stays on its host
            if name == "new_tab" { local_host() } else { inner.host_of(focus) }
        };
        let sessions = zmx_sessions(&host);
        (host, sessions)
    } else {
        (String::new(), HashMap::new())
    };
    let changed = {
        let shared = app.state::<Shared>();
        let mut inner = shared.0.lock().unwrap();
        let n = inner.ws.tabs.len();
        let cur = inner.ws.current_tab;
        let focus = inner.current().map(|t| t.focus);
        match name.as_str() {
            "new_tab" => {
                let leaf = inner.new_terminal(focus, &host, &sessions);
                let id = leaf.first_leaf();
                inner.ws.tabs.push(Tab { layout: leaf, focus: id });
                inner.ws.current_tab = inner.ws.tabs.len() - 1;
                true
            }
            "dashboard" => {
                let id = inner.next_id;
                inner.next_id += 1;
                inner.ws.tabs.push(Tab { layout: Node::Leaf { pane: Pane::Dashboard, id }, focus: id });
                inner.ws.current_tab = inner.ws.tabs.len() - 1;
                true
            }
            "new_split" => {
                let dir = if arg == "down" { Dir::Vertical } else { Dir::Horizontal };
                let leaf = inner.new_terminal(focus, &host, &sessions);
                let id = leaf.first_leaf();
                match (focus, inner.current()) {
                    (Some(f), Some(t)) => {
                        let done = t.layout.split(f, dir, &leaf);
                        if done {
                            t.focus = id;
                        }
                        done
                    }
                    _ => false,
                }
            }
            "close_tab" if n > 0 => {
                // closing a tab ends its sessions (arg: tab number, default the current one)
                let idx = arg.parse::<usize>().ok().filter(|i| (1..=n).contains(i)).map_or(cur, |i| i - 1);
                let mut gone = Vec::new();
                inner.ws.tabs.remove(idx).layout.leaves(&mut gone);
                for (id, pane) in gone {
                    kill.extend(inner.ptys.remove(&id));
                    inner.cwd.remove(&id);
                    if let Pane::Terminal { host, session } = pane {
                        doomed.push((host, session));
                    }
                }
                let cur = if idx < cur { cur - 1 } else { cur };
                inner.ws.current_tab = cur.min(inner.ws.tabs.len().saturating_sub(1));
                true
            }
            "next_tab" if n > 0 => {
                inner.ws.current_tab = (cur + 1) % n;
                true
            }
            "previous_tab" if n > 0 => {
                inner.ws.current_tab = (cur + n - 1) % n;
                true
            }
            "last_tab" if n > 0 => {
                inner.ws.current_tab = n - 1;
                true
            }
            "goto_tab" => match arg.parse::<usize>() {
                Ok(i) if i >= 1 && i <= n => {
                    inner.ws.current_tab = i - 1;
                    true
                }
                _ => false,
            },
            "goto_split" => {
                let mut rects = Vec::new();
                if let Some(t) = inner.current() {
                    t.layout.rects(pane_area(size), &mut rects);
                    if let Some(to) = neighbour(&rects, t.focus, &arg) {
                        t.focus = to;
                    }
                }
                false
            }
            "quit" => {
                drop(inner);
                app.exit(0); // the saved workspace stays; sessions keep running
                return Ok(());
            }
            _ => false,
        }
    };
    for mut p in kill {
        let _ = p.killer.kill();
    }
    for (host, session) in &doomed {
        zmx_kill(host, session);
    }
    let change = match name.as_str() {
        _ if !changed => Change::None,
        "next_tab" | "previous_tab" | "last_tab" | "goto_tab" => Change::View,
        _ => Change::Local,
    };
    sync(&app, true, change);
    Ok(())
}

// ---------------------------------------------------------------- dashboard

#[derive(Serialize)]
struct DashInfo {
    local: String,
    /// this machine first, then every other host the workspace knows
    hosts: Vec<String>,
    /// (host, session) of the terminal panes that are open
    open: Vec<(String, String)>,
}

#[tauri::command]
fn dash_info(state: State<Shared>) -> DashInfo {
    let inner = state.0.lock().unwrap();
    let local = local_host();
    let mut hosts = vec![local.clone()];
    let mut open = Vec::new();
    for (_, pane) in inner.all_leaves() {
        if let Pane::Terminal { host, session } = pane {
            if !hosts.contains(&host) {
                hosts.push(host.clone());
            }
            open.push((host, session));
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

/// End a session from the dashboard; panes showing it go away.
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
            inner.cwd.remove(id);
            inner.remove_pane(*id);
        }
        (kill, !ids.is_empty())
    };
    for mut p in kill {
        let _ = p.killer.kill();
    }
    zmx_kill(&host, &session);
    if removed {
        sync(&app, false, Change::Local);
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

/// From the palette: open a session or a site in a new tab ("tab") or next
/// to the focused pane ("right" / "down"). What is already open is not
/// opened twice: we go to it.
#[tauri::command]
async fn open_pane(
    app: AppHandle,
    kind: String,
    host: String,
    session: String,
    url: String,
    place: String,
) -> Result<(), String> {
    let Pick { mut want, sessions, host, local } = pick(&kind, &host, &session, &url)?;
    {
        let shared = app.state::<Shared>();
        let mut inner = shared.0.lock().unwrap();
        if let Some(sessions) = &sessions {
            if let Node::Leaf { pane, .. } = inner.new_terminal(None, &host, sessions) {
                want = Some(pane);
            }
        }
        let Some(pane) = want else { return Err("nothing to open".into()) };
        if kind == "terminal" && host != local && !inner.ws.hosts.contains(&host) {
            inner.ws.hosts.push(host.clone());
        }
        let existing = inner.all_leaves().into_iter().find(|(_, p)| *p == pane).map(|(i, _)| i);
        if let Some(there) = existing {
            if let Some(i) = inner.ws.tabs.iter().position(|t| t.layout.find(there).is_some()) {
                inner.ws.current_tab = i;
                inner.ws.tabs[i].focus = there;
            }
        } else {
            let id = inner.next_id;
            inner.next_id += 1;
            let leaf = Node::Leaf { pane, id };
            let dir = match place.as_str() {
                "right" => Some(Dir::Horizontal),
                "down" => Some(Dir::Vertical),
                _ => None,
            };
            let mut placed = false;
            if let (Some(dir), Some(t)) = (dir, inner.current()) {
                let focus = t.focus;
                placed = t.layout.split(focus, dir, &leaf);
                if placed {
                    t.focus = id;
                }
            }
            if !placed {
                inner.ws.tabs.push(Tab { layout: leaf, focus: id });
                inner.ws.current_tab = inner.ws.tabs.len() - 1;
            }
        }
    }
    palette_set(&app, false);
    sync(&app, true, Change::Local);
    Ok(())
}

/// The dashboard pane that called this becomes what was picked:
///   kind "terminal": session `session` on `host` (empty session: a new one;
///                    already open: go to that pane instead)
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
    let Pick { mut want, sessions, host, local } = pick(&kind, &host, &session, &url)?;
    {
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
        if kind == "terminal" && host != local && !inner.ws.hosts.contains(&host) {
            inner.ws.hosts.push(host.clone());
        }
        let existing = want
            .as_ref()
            .and_then(|w| inner.all_leaves().into_iter().find(|(_, p)| p == w))
            .map(|(i, _)| i);
        match (want, existing) {
            // already open: the dashboard goes away and we go to that pane
            (Some(_), Some(there)) => {
                inner.remove_pane(id);
                if let Some(i) = inner.ws.tabs.iter().position(|t| t.layout.find(there).is_some()) {
                    inner.ws.current_tab = i;
                    inner.ws.tabs[i].focus = there;
                }
            }
            (Some(pane), None) => {
                let new_id = inner.next_id;
                inner.next_id += 1;
                for t in &mut inner.ws.tabs {
                    if t.layout.replace(id, &pane, new_id) && t.focus == id {
                        t.focus = new_id;
                    }
                }
            }
            (None, _) => inner.remove_pane(id),
        }
    }
    sync(&app, true, Change::Local);
    Ok(())
}

// ---------------------------------------------------------------- main

fn usage() -> ! {
    eprintln!("usage: teleportty [--new | --share | --open UUID | --list | --version]");
    std::process::exit(2);
}

fn list() {
    let current = last_uuid();
    let mut rows = Vec::new();
    for entry in std::fs::read_dir(state_dir().join("workspaces")).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if let Some(ws) = name.strip_suffix(".json").and_then(read_ws) {
            let mut leaves = Vec::new();
            ws.tabs.iter().for_each(|t| t.layout.leaves(&mut leaves));
            rows.push(format!(
                "{} {}  {:<12} {:<7} {} tabs, {} panes",
                if current.as_deref() == Some(ws.uuid.as_str()) { "*" } else { " " },
                ws.uuid,
                ws.name,
                if ws.shared { "shared" } else { "local" },
                ws.tabs.len(),
                leaves.len()
            ));
        }
    }
    rows.sort();
    rows.iter().for_each(|r| println!("{r}"));
}

/// The workspace the command line asks for (None: a new one).
fn choose() -> Option<Workspace> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        [] => last_uuid().as_deref().and_then(read_ws),
        ["--new"] => None,
        ["--list"] => {
            list();
            std::process::exit(0);
        }
        ["--share"] => {
            let mut ws = last_uuid().as_deref().and_then(read_ws).unwrap_or_else(|| load(None).ws);
            ws.shared = true;
            println!("{}", ws.uuid);
            Some(ws)
        }
        ["--open", uuid] => {
            let Ok(id) = uuid::Uuid::parse_str(uuid) else { usage() };
            let local = read_ws(&id.to_string());
            let mut ws = local.or_else(|| {
                // not on this machine yet: the newest copy on the relays
                tauri::async_runtime::block_on(share::fetch(id))
                    .iter()
                    .filter_map(|json| serde_json::from_str::<Workspace>(json).ok())
                    .filter(|w| !w.tabs.is_empty())
                    .max_by_key(|w| (w.revision, w.updated_at))
            });
            match ws.as_mut() {
                Some(w) => {
                    w.uuid = id.to_string();
                    w.shared = true;
                    w.current_tab = 0;
                }
                None => {
                    eprintln!("teleportty: workspace {id} not found on the relays");
                    std::process::exit(1);
                }
            }
            ws
        }
        _ => usage(),
    }
}

fn main() {
    // before anything is read or written
    if std::env::args().nth(1).as_deref() == Some("--version") {
        println!("teleportty {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    // this executable as it is now (an update moves the file away later)
    let exe = tauri::utils::platform::current_exe().or_else(|_| std::env::current_exe()).unwrap_or_default();
    migrate_old_name();
    let inner = load(choose());
    write_file(&state_dir().join("current"), &inner.ws.uuid);
    let mut share = None;
    let mut share_tx = None;
    if inner.ws.shared {
        if let Ok(uuid) = uuid::Uuid::parse_str(&inner.ws.uuid) {
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            share = Some((uuid, rx));
            share_tx = Some(tx);
        }
    }
    let config = config::load();
    let (hairline, init_script, update_check) = (config.hairline, config.init_script.clone(), config.update_check);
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
            pty_start, pty_write, pty_resize, pane_focused, get_tabs, action, refocus,
            dash_info, dash_sessions, dash_open, dash_kill, open_pane, palette_close, pane_info, pane_attention, pane_title,
            update::get_update
        ])
        .setup(move |app| {
            let window = WindowBuilder::new(app, "main")
                .title("teleportty")
                .inner_size(1280.0, 720.0)
                // shows through the 1px gaps between panes
                .background_color(tauri::window::Color(hairline.0, hairline.1, hairline.2, 255))
                .build()?;
            window.add_child(
                WebviewBuilder::new("frame", WebviewUrl::App("frame.html".into()))
                    .initialization_script(&init_script),
                LogicalPosition::new(0.0, 0.0),
                LogicalSize::new(1280.0, BAR_H),
            )?;
            // the launcher: created once, hidden until asked for
            let palette = window.add_child(
                WebviewBuilder::new("palette", WebviewUrl::App("palette.html".into()))
                    .initialization_script(&init_script)
                    .transparent(true),
                LogicalPosition::new(0.0, 0.0),
                LogicalSize::new(1280.0, 720.0),
            )?;
            palette.hide()?;
            grab_shortcuts(app.handle(), &window);
            let handle = app.handle().clone();
            window.on_window_event(move |event| {
                if let WindowEvent::Resized(_) = event {
                    sync(&handle, false, Change::None);
                }
            });
            sync(app.handle(), true, Change::View);
            if let Some((uuid, rx)) = share.take() {
                tauri::async_runtime::spawn(share::run(app.handle().clone(), uuid, rx));
            }
            update::start(app.handle(), update_check);
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("error while running teleportty");
}
