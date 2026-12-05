//! Self-update: the installed executable replaces itself with a newer one
//! from the release endpoint (`plugins.updater` in tauri.conf.json).
//!
//! - A few seconds after start, then once a day: ask the endpoint for
//!   `latest.json`. A failure is one line on stderr, nothing else.
//! - A newer version only shows a note in the tab bar and a row in the
//!   palette. Nothing is downloaded until the user asks for it.
//! - Asked: download, check the signature against the public key built into
//!   this program, and put the new file in place of this executable. The
//!   running program stays the old one until it is started again.
//! - Never restarts by itself (the user chooses when; the zmx sessions stay).
//!
//! The payload is the bare executable. tauri-plugin-updater has no bundle
//! type for that: on Linux everything that is not a .deb or .rpm goes down
//! its AppImage path, which writes a signed ELF file over the path of the
//! running executable. That is what we rely on.
//!
//! Off with `[update] check = false` in the config file, and when the
//! directory of the executable is not writable (a system-wide install is
//! updated by whoever installed it).

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager};
use tauri_plugin_updater::UpdaterExt;

const FIRST_CHECK: Duration = Duration::from_secs(5);
const CHECK_EVERY: Duration = Duration::from_secs(24 * 60 * 60);
/// for one request, the download included
const TIMEOUT: Duration = Duration::from_secs(10 * 60);

#[derive(Clone, Copy, PartialEq)]
enum Phase {
    /// nothing newer known
    Idle,
    /// a newer version exists; nothing downloaded
    Available,
    /// downloading / installing
    Installing,
    /// the new file is in place; this process is still the old one
    Ready,
    /// download, signature check or install failed (can be tried again)
    Failed,
}

struct Inner {
    phase: Phase,
    version: String,
    update: Option<tauri_plugin_updater::Update>,
}

pub struct State {
    inner: Mutex<Inner>,
    /// this executable, as it was started (after an install /proc/self/exe
    /// names the file that was moved away)
    exe: PathBuf,
}

impl State {
    pub fn new(exe: PathBuf) -> Self {
        State { inner: Mutex::new(Inner { phase: Phase::Idle, version: String::new(), update: None }), exe }
    }
}

/// What the tab bar and the palette show.
#[derive(Serialize, Clone)]
pub struct Info {
    /// none | available | installing | ready | failed
    state: &'static str,
    version: String,
}

fn info(inner: &Inner) -> Info {
    let state = match inner.phase {
        Phase::Idle => "none",
        Phase::Available => "available",
        Phase::Installing => "installing",
        Phase::Ready => "ready",
        Phase::Failed => "failed",
    };
    Info { state, version: inner.version.clone() }
}

#[tauri::command]
pub fn get_update(state: tauri::State<State>) -> Info {
    info(&state.inner.lock().unwrap())
}

fn set(app: &AppHandle, change: impl FnOnce(&mut Inner)) {
    let payload = {
        let state = app.state::<State>();
        let mut inner = state.inner.lock().unwrap();
        change(&mut inner);
        info(&inner)
    };
    // to every tab bar and palette, whatever window they are in
    let _ = app.emit("update", payload);
}

/// Endpoint and public key for testing, from the environment. Debug builds
/// only: a release build does not contain this code.
#[cfg(debug_assertions)]
fn overrides() -> (Option<String>, Option<String>) {
    let var = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
    (var("TELEPORTTY_UPDATE_URL"), var("TELEPORTTY_UPDATE_PUBKEY"))
}

#[cfg(not(debug_assertions))]
fn overrides() -> (Option<String>, Option<String>) {
    (None, None)
}

fn updater(app: &AppHandle) -> Result<tauri_plugin_updater::Updater, String> {
    let mut builder = app.updater_builder().timeout(TIMEOUT);
    let (url, pubkey) = overrides();
    if let Some(url) = url {
        let url = url.parse().map_err(|e| format!("TELEPORTTY_UPDATE_URL: {e}"))?;
        builder = builder.endpoints(vec![url]).map_err(|e| e.to_string())?;
    }
    if let Some(pubkey) = pubkey {
        builder = builder.pubkey(pubkey);
    }
    builder.build().map_err(|e| e.to_string())
}

async fn check(app: &AppHandle) {
    {
        let state = app.state::<State>();
        let inner = state.inner.lock().unwrap();
        if matches!(inner.phase, Phase::Installing | Phase::Ready) {
            return;
        }
    }
    let found = match updater(app) {
        Ok(updater) => updater.check().await.map_err(|e| e.to_string()),
        Err(e) => Err(e),
    };
    match found {
        Ok(found) => set(app, |inner| {
            // the user may have started an install while we were asking
            if matches!(inner.phase, Phase::Installing | Phase::Ready) {
                return;
            }
            match found {
                Some(update) => {
                    inner.phase = Phase::Available;
                    inner.version = update.version.clone();
                    inner.update = Some(update);
                }
                None => {
                    inner.phase = Phase::Idle;
                    inner.version.clear();
                    inner.update = None;
                }
            }
        }),
        Err(e) => eprintln!("teleportty: update check failed: {e}"),
    }
}

#[cfg(target_os = "linux")]
fn writable(dir: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(path) = std::ffi::CString::new(dir.as_os_str().as_bytes()) else { return false };
    // SAFETY: `path` is a valid NUL-terminated string for the length of the call
    unsafe { libc::access(path.as_ptr(), libc::W_OK | libc::X_OK) == 0 }
}

#[cfg(not(target_os = "linux"))]
fn writable(_dir: &Path) -> bool {
    false // only the Linux executable is published
}

/// Start the background checks (`enabled`: `[update] check` of the config file).
pub fn start(app: &AppHandle, enabled: bool) {
    if !enabled {
        return;
    }
    let exe = app.state::<State>().exe.clone();
    let dir = exe.parent().unwrap_or(Path::new("/"));
    if !writable(dir) {
        eprintln!(
            "teleportty: no update checks: updates need a user-writable install location ({} is not writable)",
            dir.display()
        );
        return;
    }
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(FIRST_CHECK).await;
        loop {
            check(&app).await;
            tokio::time::sleep(CHECK_EVERY).await;
        }
    });
}

/// The user asked for the update: download, verify, put in place.
pub fn install(app: &AppHandle) {
    let mut taken = None;
    set(app, |inner| {
        if matches!(inner.phase, Phase::Available | Phase::Failed) {
            taken = inner.update.clone();
            if taken.is_some() {
                inner.phase = Phase::Installing;
            }
        }
    });
    let Some(update) = taken else { return };
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        // `download_and_install` checks the signature before it touches the executable
        match update.download_and_install(|_, _| {}, || {}).await {
            Ok(()) => {
                eprintln!("teleportty: installed {}; it runs from the next start", update.version);
                set(&app, |inner| inner.phase = Phase::Ready);
            }
            Err(e) => {
                eprintln!("teleportty: update to {} failed: {e}", update.version);
                set(&app, |inner| inner.phase = Phase::Failed);
            }
        }
    });
}

/// After an install: start the new executable and leave. The zmx sessions
/// keep running; the new process opens the same workspace with the windows
/// that are open now (`--restore`) and attaches again.
pub fn restart(app: &AppHandle) {
    let state = app.state::<State>();
    if state.inner.lock().unwrap().phase != Phase::Ready {
        return;
    }
    // "the workspace used last" is the one that is open; `quit` records
    // which of its windows are open before leaving
    match std::process::Command::new(&state.exe).arg("--restore").stdin(std::process::Stdio::null()).spawn() {
        Ok(_) => crate::quit(app),
        Err(e) => eprintln!("teleportty: could not start {}: {e}", state.exe.display()),
    }
}
