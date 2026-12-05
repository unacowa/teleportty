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

// Output comes as raw bytes. The Rust side sends no more than xterm.js keeps
// up with: it is told how much has been processed (`pty_ack`), this often.
const ACK_EVERY = 64 * 1024;
// the channel of the current start (what is left of an earlier one is not reported)
let feed = null;

// A pane on another machine whose command failed there (or whose connection
// broke, with `[ssh] reconnect = false`) stays in place: Enter starts it again.
let dead = false;
// The connection of a pane on another machine, as the Rust side reports it
// (it makes the connection, and makes it again when it is lost):
// { state: "waiting" | "connecting" | "up", until, reason, was_up }; null: a
// local pane. While it is not up the pane is "away": the screen stays as it
// was, faded, and the label line says what is going on.
let link = null;
const away = () => !!link && link.state !== "up";

// What the program in this pane says about itself (OSC 7501, OSC 9;4), as
// the Rust side keeps it: { state, word, text }; null: nothing to show.
let status = null;

// Where this pane is: host and session, with the connection state.
const where = document.getElementById("where");
let info = null;
function showWhere() {
  document.body.classList.toggle("away", away());
  if (!info) return;
  where.textContent = "";
  const st = document.createElement("span");
  st.className = "st " + (dead || away() ? "warn" : "ok");
  where.append(st, `${info.host} · ${info.session}`);
  if (status && !dead && !away()) {
    // the program's own text is shown as plain text, after our word for the state
    const prog = document.createElement("span");
    prog.className = "prog " + status.state;
    prog.textContent = status.word + (status.text ? ` · ${status.text}` : "");
    where.appendChild(prog);
  }
  let text = "";
  if (dead) {
    text = "disconnected · Enter to reconnect";
  } else if (away()) {
    text = link.was_up ? "reconnecting…" : "connecting…";
    if (link.state === "waiting") {
      const secs = Math.max(0, Math.ceil((link.until - Date.now()) / 1000));
      text += ` (next try in ${secs} s) · Enter to try now`;
    }
    if (link.reason) text += ` · ${link.reason}`;
  }
  if (text) {
    const note = document.createElement("span");
    note.className = "note";
    note.textContent = text;
    where.appendChild(note);
  }
}
invoke("pane_info").then((i) => { info = i; showWhere(); });

// the countdown of a waiting pane
let ticking = 0;
function setLink(l) {
  link = l ? { ...l, until: Date.now() + l.wait_ms } : null;
  clearInterval(ticking);
  if (link && link.state === "waiting") ticking = setInterval(showWhere, 500);
  showWhere();
}

function start() {
  dead = false;
  status = null; // (the Rust side forgets it too: zmx does not repeat it)
  showWhere();
  // a channel numbers its messages: each start needs a new one (the Rust
  // side keeps it over the reconnections of a pane on another machine)
  const onData = new Channel();
  let done = 0; // bytes processed and not yet reported
  feed = onData;
  onData.onmessage = (buf) => {
    const data = new Uint8Array(buf);
    term.write(data, () => {
      if (feed !== onData) return;
      done += data.length;
      if (done >= ACK_EVERY) {
        invoke("pty_ack", { n: done });
        done = 0;
      }
    });
  };
  invoke("pty_start", { onData, cols: term.cols, rows: term.rows })
    .then(() => invoke("pane_link")).then(setLink)
    .catch((e) => term.write(`\r\n[teleportty] ${e}\r\n`));
}

// (events reach every webview: take only the one for this pane)
const myLabel = window.__TAURI__.webview.getCurrentWebview().label;
const { listen } = window.__TAURI__.event;
const listening = Promise.all([
  listen("pty_exit", (e) => {
    if (e.payload.label !== myLabel) return;
    dead = true;
    setLink(null);
    const { code, host } = e.payload;
    term.write(`\r\n\x1b[0m\x1b[33m[teleportty] The connection to ${host} ended (ssh exit code ${code}). Press Enter to reconnect.\x1b[0m\r\n`);
  }),
  listen("link", (e) => { if (e.payload.label === myLabel) setLink(e.payload); }),
  listen("status", (e) => {
    if (e.payload.label !== myLabel) return;
    status = e.payload.word ? e.payload : null;
    showWhere();
  }),
  // "Reconnect now": a pane that gave up starts again, like Enter in it
  listen("reconnect", (e) => {
    if (dead && info && (!e.payload.host || e.payload.host === info.host)) restart();
  }),
]);
function restart() {
  term.reset();
  start();
}

// Programs asking for attention, and titles. The Rust side decides what to
// do (mark the tab, desktop notification).
const attention = (kind, title, body) => invoke("pane_attention", { kind, title: title || "", body: body || "" });
term.onBell(() => attention("bell"));
// The status of the program (`[attention] program_status`). The Rust side
// reads the reports and keeps the records (status.rs); they go there one
// after the other, in the order they came.
const STATUS = CONF.program_status !== false;
let reports = Promise.resolve();
const report = (what, data) => {
  reports = reports.then(() => invoke("pane_status", { what, data: data || "" })).catch(() => {});
};
// OSC 9 ; text            (iTerm2 style)
// OSC 9 ; 4 ; st ; pr     (ConEmu: a progress report, not a message)
term.parser.registerOscHandler(9, (data) => {
  if (/^4;/.test(data)) { if (STATUS) report("9", data); }
  else if (!/^\d+;/.test(data)) attention("notify", "", data);
  return true;
});
if (STATUS) {
  // OSC 7501 ; key=value : key=value …   (Program Status Protocol)
  // OSC 7501 ; ?                         (is it supported: answered with what is accepted)
  term.parser.registerOscHandler(7501, (data) => {
    if (data.trim() !== "?") report("7501", data);
    else if (!dead && !away()) {
      invoke("pty_write", { data: "\x1b]7501;?:states=idle,working,done,blocked,error:kinds=permission,question,auth\x1b\\" });
    }
    return true;
  });
  // a new shell prompt (OSC 133 ; A) ends what was working or blocked; a full reset (RIS) ends everything
  term.parser.registerOscHandler(133, (data) => { if (data[0] === "A") report("prompt"); return false; });
  term.parser.registerEscHandler({ final: "c" }, () => { report("reset"); return false; });
  // typing into the pane: what was finished or failed has been seen
  term.onKey(() => { if (status && (status.state === "done" || status.state === "error")) report("typed"); });
}
// OSC 777 ; notify ; title ; body
term.parser.registerOscHandler(777, (data) => {
  const [what, title, ...body] = data.split(";");
  if (what === "notify") attention("notify", title, body.join(";"));
  return true;
});
term.onTitleChange((title) => invoke("pane_title", { title }));

term.onData((data) => {
  if (dead) {
    if (data === "\r") restart();
    return;
  }
  // waiting for the connection: nothing to type into; Enter tries now
  if (link && link.state === "waiting") {
    if (data === "\r") invoke("link_retry");
    return;
  }
  invoke("pty_write", { data });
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
listen("panes", (e) => { if (myLabel in e.payload) showState(e.payload[myLabel]); });
invoke("pane_state").then(showState);

refit();
listening.then(start);
if (document.hasFocus()) term.focus();
