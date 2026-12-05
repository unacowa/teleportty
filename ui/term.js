// One terminal pane: xterm.js attached to the PTY the Rust side opens for
// this webview (the pane is identified by the webview label).
const { invoke, Channel } = window.__TAURI__.core;

// colours, font and keys come from the user's config (see config.rs)
const CONF = window.__TELEPORTTY || {};
const term = new Terminal({
  fontFamily: (CONF.font || {}).family || "monospace",
  fontSize: (CONF.font || {}).size || 13,
  cursorBlink: true,
  // xterm.js ITheme: background, foreground, cursor, selection, and the 16
  // ANSI colours when a theme file gives them
  theme: CONF.theme || {
    background: "#0f1011", foreground: "#ededef", cursor: "#ededef", cursorAccent: "#0f1011",
    selectionBackground: "#3c4564",
  },
});
const fit = new FitAddon.FitAddon();
term.loadAddon(fit);
term.open(document.getElementById("term"));

function refit() {
  // hidden / not yet placed panes have no usable size
  if (window.innerWidth > 40 && window.innerHeight > 40) fit.fit();
}

// The app's shortcuts never get here: the window takes them first (Rust
// side). Only what belongs to this pane is handled: copy and paste.
term.attachCustomKeyEventHandler((e) => {
  if (!(e.ctrlKey && e.shiftKey && !e.altKey)) return true;
  const k = (e.key || "").toLowerCase();
  if (k === "c") {
    if (e.type === "keydown") document.execCommand("copy"); // xterm fills the clipboard
    return false;
  }
  if (k === "v") return false; // the webview's own paste -> xterm paste handler
  return true;
});

function decode(b64) {
  const bin = atob(b64);
  const out = new Uint8Array(bin.length);
  for (let i = 0; i < bin.length; i++) out[i] = bin.charCodeAt(i);
  return out;
}

// A connection to another machine that failed or broke leaves the pane in
// place: Enter connects again.
let dead = false;

// Where this pane is: host and session, with the connection state.
const where = document.getElementById("where");
let info = null;
function showWhere() {
  if (!info) return;
  where.textContent = "";
  const st = document.createElement("span");
  st.className = "st " + (dead ? "warn" : "ok");
  where.append(st, `${info.host} · ${info.session}`);
  if (dead) {
    const note = document.createElement("span");
    note.className = "note";
    note.textContent = "disconnected · Enter to reconnect";
    where.appendChild(note);
  }
}
invoke("pane_info").then((i) => { info = i; showWhere(); });

function start() {
  dead = false;
  showWhere();
  // a channel numbers its messages: each connection needs a new one
  const onData = new Channel();
  onData.onmessage = (b64) => term.write(decode(b64));
  invoke("pty_start", { onData, cols: term.cols, rows: term.rows })
    .catch((e) => term.write(`\r\n[teleportty] ${e}\r\n`));
}

// (events reach every webview: take only the one for this pane)
const myLabel = window.__TAURI__.webview.getCurrentWebview().label;
window.__TAURI__.event.listen("pty_exit", (e) => {
  if (e.payload.label !== myLabel) return;
  dead = true;
  showWhere();
  const { code, host } = e.payload;
  term.write(`\r\n\x1b[0m\x1b[33m[teleportty] The connection to ${host} ended (ssh exit code ${code}). Press Enter to reconnect.\x1b[0m\r\n`);
});

// Programs asking for attention, and titles. The Rust side decides what to
// do (mark the tab, desktop notification).
const attention = (kind, title, body) => invoke("pane_attention", { kind, title: title || "", body: body || "" });
term.onBell(() => attention("bell"));
// OSC 9 ; text            (iTerm2 style; "9;4;..." is a progress report, not a message)
term.parser.registerOscHandler(9, (data) => {
  if (!/^\d+;/.test(data)) attention("notify", "", data);
  return true;
});
// OSC 777 ; notify ; title ; body
term.parser.registerOscHandler(777, (data) => {
  const [what, title, ...body] = data.split(";");
  if (what === "notify") attention("notify", title, body.join(";"));
  return true;
});
term.onTitleChange((title) => invoke("pane_title", { title }));

term.onData((data) => {
  if (!dead) return invoke("pty_write", { data });
  if (data === "\r") {
    term.reset();
    start();
  }
});
term.onResize(({ cols, rows }) => invoke("pty_resize", { cols, rows }));
window.addEventListener("resize", refit);
// Taking the keyboard makes this the active pane of its tab (Rust side).
window.addEventListener("focus", () => {
  term.focus();
  invoke("pane_focused");
});

// Active / inactive pane of a split: decided by the Rust side (the tab's
// focus), not by the keyboard focus, so the palette or another application
// taking the keyboard changes nothing here.
function showState(state) {
  document.body.classList.toggle("active", state === "active");
  document.body.classList.toggle("inactive", state === "inactive");
}
window.__TAURI__.event.listen("panes", (e) => { if (myLabel in e.payload) showState(e.payload[myLabel]); });
invoke("pane_state").then(showState);

refit();
start();
if (document.hasFocus()) term.focus();
