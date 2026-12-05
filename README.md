# teleportty

A terminal workspace whose terminals are [zmx](https://zmx.sh) sessions, on this
machine or on others over ssh.

- A **workspace** holds named **windows**; a window holds **tabs**; a tab is
  split into **panes**; every pane is its own webview.
- A terminal pane is xterm.js attached to `zmx attach SESSION`, run locally or
  through the system `ssh`. Closing a window does not end the sessions;
  opening it again attaches to them again.
- A pane can also show a web site.
- A workspace (its windows, their tabs and splits, and which session is where)
  has a UUID. A shared workspace is also kept, encrypted, on Nostr relays and
  can be opened on another machine by that UUID. Only the layout is shared;
  the terminals themselves are reached over ssh.

## Status

Early. Linux x86_64 only. Expect changes.

## Requirements

- Linux, x86_64, glibc 2.35 or newer
- The WebKitGTK 4.1 runtime
  - Arch: `webkit2gtk-4.1`
  - Debian/Ubuntu: `libwebkit2gtk-4.1-0`
  - Fedora: `webkit2gtk4.1`
- `zmx` on the `PATH` of the session teleportty is started from
- Optional: `ssh` (sessions on other machines; they need `zmx` too),
  `notify-send` (desktop notifications)

## Install

There is one file to install: the executable. It must live in a directory you
can write to (teleportty updates itself by replacing that file).

By hand:

```sh
mkdir -p ~/.local/bin
curl -fL -o ~/.local/bin/teleportty \
  https://github.com/unacowa/teleportty/releases/latest/download/teleportty-x86_64-linux
chmod +x ~/.local/bin/teleportty
```

Make sure `~/.local/bin` is on your `PATH`. For an entry in the application
menu, add a `teleportty.desktop` file to `~/.local/share/applications`
(`Exec=` the full path of the executable).

Or with the script, which does the same, checks the requirements, and adds the
menu entry and its icon:

```sh
curl -fLO https://github.com/unacowa/teleportty/releases/latest/download/install.sh
less install.sh
sh install.sh
```

It installs `~/.local/bin/teleportty`,
`~/.local/share/applications/teleportty.desktop` and
`~/.local/share/icons/hicolor/512x512/apps/teleportty.png` (`PREFIX` and
`XDG_DATA_HOME` change the places). It does not use root.

This first download is protected by HTTPS only. Later updates are checked
against a signature (see Updating).

## First run

```sh
teleportty
```

shows the **window list** of the workspace: `New window` first, then one row
per window with its name, number of tabs, the machines its terminals are on,
when it was last used on this machine, and whether it is open here. Type to
filter, `↑` `↓` to select, `Enter` to open (or click). `New window` asks for a
name (empty: `Window N`) and opens the window with one terminal on this
machine. The list is shown at every start, also when the workspace has one
window or none.

In a window, the button at the right of the tab bar (`Ctrl Shift P`) opens the
palette: type to find a session, to start a new one (`HOST` or `HOST NAME` for
another machine), to open a URL, to go to another window, or to run an action.
The palette and the session list (`List all sessions`) cover every window of
the workspace. A session is in the workspace only once: opening one that is
already in some window goes to that window, tab and pane (the window is opened
if it is closed here).

```
teleportty                 the window list of the workspace used last
teleportty --window NAME   open that window directly, skipping the list
teleportty --new           start a new workspace
teleportty --share         share the workspace used last; prints its UUID
teleportty --open UUID     open a shared workspace by UUID
teleportty --list          list the workspaces on this machine and their windows
teleportty --list-themes   list the colour themes `[theme] name` can take
teleportty --version       print the version
```

`--window NAME` can follow `--new`, `--share` or `--open UUID`. If several
windows have that name, the one used last on this machine is opened; if none
has, the list is shown with a note. The window list covers the windows of one
workspace (one UUID).

Whoever knows the UUID of a shared workspace can read and change it: treat it
as a secret. Relays: the built-in list, or `TELEPORTTY_RELAYS` (comma
separated).

## Windows

Every window of the workspace is its own OS window, with its own tab bar and
palette; the title bar shows `NAME — teleportty`, and the name is also at the
right of the tab bar (click it for the list of windows). A window is open at
most once on a machine: choosing one that is open brings it to the front (as
far as the window system lets a program do that).

Palette actions:

| Action | What it does |
| --- | --- |
| `Open window…` | the window list; the choice opens in a new OS window |
| `New window…` | asks for a name; a new window with one terminal on this machine |
| `Rename this window…` | the name is shared, like the rest of the window; two windows may have the same name |
| `Move tab to window…`, `Move tab to new window` | the tab's sessions keep running; the other window is opened if it is closed here |
| `Close this window` | see below |
| `Delete this window…` | asks again (`Delete "NAME" and end its N sessions`); the window leaves the workspace on every machine and its sessions are ended |
| `Quit teleportty` | see below |

What ends what:

- **Closing a window** (the close button of the OS window, `Ctrl Alt W`, the
  palette) closes it on this machine only. The window stays in the workspace,
  its sessions keep running, and it can be opened again from the list.
  Closing the last open window ends teleportty.
- **Quit** (`Ctrl Shift Q`) closes every window of this teleportty and ends
  it. Nothing else changes: the windows stay in the workspace, the sessions
  keep running.
- **Closing a tab** ends its sessions. A window whose last tab is closed is
  removed from the workspace, like a deleted one. A workspace may have no
  windows.

## Sharing

A shared workspace (`--share`, `--open UUID`) is kept on the relays as one
encrypted event for the index (workspace name, known hosts, the order and
names of the windows) and one per window (its name, tabs and splits). Each is
replaced on its own, the newer one winning, so a change to one window on one
machine and a change to another window on another machine both survive. A
deleted window is replaced by a deletion mark; a deletion is final.

`--open UUID` fetches the index and every window before the list is shown.
While teleportty runs, changes made elsewhere are applied as they arrive: to
the windows that are open here at once, to the others in the list.

Not shared, for this machine only: which windows are open, each window's
current tab and focused pane, its size, and when it was last used here.

## Other machines: connections that come back

A terminal pane on another machine is an `ssh` to that machine running
`zmx attach`. The session lives there and is not touched by what happens to
the connection. When a connection is lost (the laptop slept, the network
changed, the link is bad) or cannot be made (the machine is not reachable
yet), the pane connects again by itself:

- It tries again after 1, 2, 4, 8, 15 and then every 30 seconds, for as long
  as the pane is open. Panes in tabs that are not showing do the same.
  Attempts to one machine start a little apart.
- It tries at once when teleportty notices that this machine was asleep, when
  `Enter` is pressed in the waiting pane, and on `Reconnect now` in the
  palette (action `reconnect`; no key by default). The last two are for every
  waiting pane of that machine.
- While it is away the pane keeps its last screen, faded, and its label line
  says `reconnecting… (next try in 8 s)` with what `ssh` last said. The tab's
  dot is half filled while one of its panes is away. Typing is dropped. When
  the connection is back, zmx draws the screen again.
- A session that ended (`exit`, or it was ended from elsewhere) closes its
  pane as before: `ssh` ending with status 0 is the end of the session,
  status 255 or a signal is a lost connection. Any other status (for example
  zmx missing on that machine) leaves the pane with the message and
  `Enter to reconnect`.
- If the other machine was restarted in between, the session is gone: the
  pane comes back with a new session of the same name.

So that a dead link is noticed in about ten seconds, teleportty starts `ssh`
with `-o ServerAliveInterval=5 -o ServerAliveCountMax=2 -o ConnectTimeout=10`.
Both can be turned off:

```toml
[ssh]
reconnect = false   # a lost connection waits for Enter in the pane
keepalive = false   # none of the options above; your ssh configuration decides
```

Authentication is `ssh`'s business as before. A login that asks for a
password asks again at every reconnection; keys in an agent do not.

## Which pane needs you: program status

A program can tell the terminal what state it is in, and teleportty shows it
for every pane, on this machine or another. Two sequences are read:

- OSC 7501, the [Program Status Protocol](https://control-codes.page/proposals/osc-7501/)
  (revision 0.4): `state` is `idle`, `working`, `blocked` (with `kind`
  `permission`, `question` or `auth`), `done`, `error` or `clear`; `progress`
  is 0 to 100; `msg` is one line of text, base64-encoded; `id` names a record
  when a program reports several.
- OSC 9;4, the ConEmu progress report: 1 and 3 are working, 2 is error, 4 is
  blocked (shown as `paused`), 0 removes it. Once a pane has sent an OSC 7501
  report, its OSC 9;4 is no longer read.

```sh
printf '\033]7501;state=working:progress=40\033\\'
printf '\033]7501;state=blocked:kind=permission:msg=%s\033\\' "$(printf 'Overwrite config.toml?' | base64 -w0)"
printf '\033]7501;state=done\033\\'
printf '\033]7501;state=clear\033\\'
printf '\033]9;4;1;40\033\\'     # OSC 9;4: 40 %
```

- The pane's label line shows a word after the session name: `working` (with
  the percentage), `needs permission`, `question`, `needs login`, `blocked`,
  `paused`, `done`, `error`, then the program's text. `idle` shows nothing.
- A tab shows the most urgent status of its panes: ◆ while one is blocked or
  has failed, ◆ for one that finished until the tab has been seen, a quiet ◇
  while one is working.
- A change into blocked, error or done while you are not looking at the pane
  sends one desktop notification (`notify-send`), at most one per pane in two
  seconds. Working never notifies.
- `Ctrl Shift A` (action `next_attention`) goes to the next pane that needs
  you: blocked ones first, then failed ones, then finished ones not seen yet,
  then bells and notifications, through every tab of every open window, and
  round again. While a pane needs you the palette lists it first, under
  `Needs you`; session rows show the status word.
- A status ends when the program says so (`state=clear`, or another state),
  on a full reset of the terminal, and when the pane's connection ends or is
  made again. A new shell prompt (OSC 133;A) ends `working` and `blocked`;
  typing into the pane ends `done` and `error`.

Limits: zmx passes both sequences through as they are but does not repeat
them to a client that attaches later. A status set before the pane was
attached (teleportty restarted, the window opened again, a connection made
again) is not shown until the program reports again. Everything in a report
is untrusted: the limits of the specification are kept, a report over a
limit or with a control character in its text is dropped, and text is shown
as plain text, cut to 200 characters. The status is local: it is not saved
and not shared. Site panes have none.

```toml
[attention]
program_status = false   # read neither sequence
```

## Keys

| Key | Action |
| --- | --- |
| `Ctrl Shift P` | palette |
| `Ctrl Shift T` | new tab (this machine) |
| `Ctrl Shift W` | close tab (ends its sessions) |
| `Ctrl Shift Q` | quit: close every window (sessions keep running) |
| `Ctrl Alt W` | close this window on this machine (sessions keep running) |
| `Ctrl PgDn`, `Ctrl Tab`, `Ctrl Shift →` | next tab |
| `Ctrl PgUp`, `Ctrl Shift Tab`, `Ctrl Shift ←` | previous tab |
| `Alt 1` … `Alt 8` | go to tab 1 … 8 |
| `Alt 9` | last tab |
| `Ctrl Shift O` | split right |
| `Ctrl Shift E` | split down |
| `Ctrl Alt ← → ↑ ↓` | go to the pane in that direction |
| `Ctrl Shift A` | go to the next pane that needs you |

In the text fields of the app itself (the palette, the window list, the
dashboard) the line-editing keys of a terminal work:

| Key | Action |
| --- | --- |
| `Ctrl H` / `Ctrl D` | delete the character before / under the cursor (`Ctrl D` in an empty field: cancel) |
| `Ctrl W`, `Alt Backspace` | delete the word before the cursor (`Ctrl W`: up to a blank) |
| `Alt D` | delete the word after the cursor |
| `Ctrl U` / `Ctrl K` | delete to the start / the end of the line |
| `Ctrl Y` | put back what `Ctrl W` `U` `K`, `Alt D`, `Alt Backspace` deleted last |
| `Ctrl A` / `Ctrl E` | start / end of the line |
| `Ctrl B` / `Ctrl F` | one character left / right |
| `Alt B` / `Alt F` | one word left / right |
| `Ctrl T` | swap the two characters at the cursor |
| `Ctrl N` / `Ctrl P` | next / previous row (`↓` / `↑`) |
| `Ctrl J`, `Ctrl M` | `Enter` |
| `Ctrl G`, `Ctrl [`, `Ctrl C` | `Esc` (`Ctrl C` with text selected copies it) |

## Configuration

`~/.config/teleportty/config.toml` (or the file named by `TELEPORTTY_CONFIG`):
keys, a colour theme by name, three theme colours, how much the inactive panes are dimmed, the terminal font (`[font]`), the interface font
(`[ui.font]`: family and base size of the tab bar, palette and lists, apart
from the terminal's), which views are drawn with the GPU (`[ui] gpu`), the command of a new session, reconnection and keep-alive of panes on other machines (`[ssh]`), the program status (`[attention]`), and the update check. See [docs/config.example.toml](docs/config.example.toml).
The file is read at start and is never shared.

No frame marks the active pane. In a tab with several panes, the terminal and
session-list panes that are not the active one are faded toward the background
and lose some colour (`[theme] inactive_opacity`, 0.5 to 1.0, default 0.7;
1.0 turns it off), and the active pane's label is brighter; a pane alone in
its tab is never dimmed. The active pane is the one the tab has its focus on:
it stays as it is while the palette is open or another application has the
keyboard. Site panes are external pages and are never dimmed.

### GPU memory

WebKitGTK gives every view that it draws with the GPU several pictures of the
view's size in GPU memory, and keeps them while the view is hidden (a pane in
another tab, the closed palette) and after it has become smaller. With a few
tabs on a 4K screen that is well over 1 GB. So teleportty draws its own views
(tab bar, palette, window and session lists, terminals) in software; they are
text and need no GPU. Site panes keep the GPU: a web page may need it for
video or WebGL.

```toml
[ui]
gpu = "sites"   # the default; "off": site panes in software too; "on": every view with the GPU
```

Measured with 4 panes, 2 more tabs and the palette opened once, on a 4K
screen: 1673 MiB of GPU memory with `"on"`, 10 MiB with `"sites"` (no site
pane open); main memory went from about 710 to about 890 MiB. A burst of
terminal output cost the same CPU time either way in that test; very heavy
output and scrolling may cost somewhat more in software. If the terminals feel
slower on your machine, `gpu = "on"` gives back the old behaviour.

### Colour themes

`[theme] name = "Dracula"` reads a theme file in
[Ghostty's format](https://ghostty.org/docs/config/reference#theme): the 16
ANSI colours, background, foreground, cursor and selection. The tab bar, the
palette and the labels follow the theme's background and foreground. The name
is the file's name (case sensitive) and is looked up in this order; the first
file found is used:

1. `~/.config/teleportty/themes/` (`$XDG_CONFIG_HOME/teleportty/themes/`)
2. `~/.config/ghostty/themes/`
3. `ghostty/themes/` under each directory of `$XDG_DATA_DIRS`
   (`/usr/local/share:/usr/share` when it is not set)

No themes come with teleportty. If Ghostty is installed, its themes are found
with no further setup (`/usr/share/ghostty/themes/`); otherwise put theme
files in the first directory. An absolute path instead of a name reads that
file. `teleportty --list-themes` prints the names that can be used. These
directories are the same whatever `TELEPORTTY_CONFIG` names.

Only the colour lines of a theme file are read: `palette = N=#rrggbb` (N from
0 to 15), `background`, `foreground`, `cursor-color`, `cursor-text`,
`selection-background` and `selection-foreground`. Every other line is
ignored, so a theme file changes colours and nothing else. `background`,
`foreground` and `accent` in `config.toml` win over the theme. Without
`accent`, the accent is the theme's bright blue (colour 12), else its blue
(colour 4): the first of the two whose contrast against the background is at
least 3:1; if neither, the built-in accent.
A theme that is not found is reported on stderr and the built-in colours are
used. A change takes effect at the next start.

The state is in `~/.local/state/teleportty/v2`: `workspaces/UUID.json` holds
what is shared about a workspace (its windows), `local/UUID.json` what belongs
to this machine. Workspace files of earlier versions (one window per
workspace, in `~/.local/state/teleportty/workspaces`) are not read and are
left where they are.

## Updating

A few seconds after start, and then once a day, teleportty asks GitHub for
`latest.json` of the latest release. If that names a newer version, the tab bar
shows `Update vX.Y.Z` and the palette gets the action `Update to vX.Y.Z`.
Nothing is downloaded before you run that action (or click the note).

The action downloads the new executable, checks its signature against the
public key built into the running program, and puts it in place of the
installed file. The running program stays the old one; the tab bar then shows
`Restart to apply vX.Y.Z`. Restart when it suits you, with the palette action
`Restart to apply the update` or by quitting and starting again. The zmx
sessions keep running through the restart and are attached again; the restart
from the palette opens the windows that were open again. The note and the
actions are there in every window.

teleportty never restarts by itself.

To turn the checks off:

```toml
[update]
check = false
```

No checks are made either when the directory of the executable is not writable
by you.

## Uninstall

```sh
sh install.sh --uninstall
```

or remove the three files listed under Install. Settings
(`~/.config/teleportty`) and state (`~/.local/state/teleportty`) are left; zmx
sessions keep running until you end them (`zmx kill NAME`).

## Build from source

Needs Rust and the WebKitGTK 4.1 development package (Arch: `webkit2gtk-4.1`;
Debian/Ubuntu: `libwebkit2gtk-4.1-dev`; Fedora: `webkit2gtk4.1-devel`).

```sh
cd src-tauri
cargo build --release
./target/release/teleportty
```

`scripts/release-local.sh VERSION` builds and signs the release files into
`dist/`; `.github/workflows/release.yml` does the same on a `v*` tag.

## License

MIT. See [LICENSE](LICENSE).
