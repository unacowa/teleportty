# teleportty

A terminal workspace whose terminals are [zmx](https://zmx.sh) sessions, on this
machine or on others over ssh.

- A **workspace** holds **tabs**; a tab is split into **panes**; every pane is
  its own webview.
- A terminal pane is xterm.js attached to `zmx attach SESSION`, run locally or
  through the system `ssh`. Closing the window does not end the sessions;
  starting teleportty again attaches to them again.
- A pane can also show a web site.
- A workspace (its tabs, splits and which session is where) has a UUID. A shared
  workspace is also kept, encrypted, on Nostr relays and can be opened on
  another machine by that UUID. Only the layout is shared; the terminals
  themselves are reached over ssh.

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

opens a new workspace with one terminal on this machine. The button at the right
of the tab bar (`Ctrl Shift P`) opens the palette: type to find a session, to
start a new one (`HOST` or `HOST NAME` for another machine), to open a URL, or
to run an action.

```
teleportty               open the workspace used last (or a new one)
teleportty --new         start a new workspace
teleportty --share       share the workspace used last; prints its UUID
teleportty --open UUID   open a shared workspace by UUID
teleportty --list        list the workspaces on this machine
teleportty --version     print the version
```

Whoever knows the UUID of a shared workspace can read and change it: treat it
as a secret. Relays: the built-in list, or `TELEPORTTY_RELAYS` (comma
separated).

Closing a tab ends its sessions. Quitting teleportty does not.

## Keys

| Key | Action |
| --- | --- |
| `Ctrl Shift P` | palette |
| `Ctrl Shift T` | new tab (this machine) |
| `Ctrl Shift W` | close tab (ends its sessions) |
| `Ctrl Shift Q` | quit (sessions keep running) |
| `Ctrl PgDn`, `Ctrl Tab`, `Ctrl Shift →` | next tab |
| `Ctrl PgUp`, `Ctrl Shift Tab`, `Ctrl Shift ←` | previous tab |
| `Alt 1` … `Alt 8` | go to tab 1 … 8 |
| `Alt 9` | last tab |
| `Ctrl Shift O` | split right |
| `Ctrl Shift E` | split down |
| `Ctrl Alt ← → ↑ ↓` | go to the pane in that direction |

## Configuration

`~/.config/teleportty/config.toml` (or the file named by `TELEPORTTY_CONFIG`):
keys, three theme colours, the terminal font, the command of a new session, and
the update check. See [docs/config.example.toml](docs/config.example.toml).
The file is read at start and is never shared.

The workspaces are in `~/.local/state/teleportty`.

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
sessions keep running through the restart and are attached again.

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
