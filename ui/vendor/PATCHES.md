# Vendored files

`xterm.js`, `xterm.css`: `@xterm/xterm` 6.0.0 (`lib/xterm.js`, `css/xterm.css`
of the npm package). `addon-fit.js`: `@xterm/addon-fit`. License:
`LICENSE-xterm.txt`.

`xterm.js` carries one change. Apply it again when the file is replaced by a
newer version.

## Longer parser time slice while there is a backlog

Where: `WriteBuffer._innerWrite` (`src/common/input/WriteBuffer.ts`; in the
minified file, search for `_innerWrite(e=0,t=!0){`). The place is marked
with a comment starting `teleportty patch`.

xterm.js parses what was written to it in time slices of 12 ms
(`WRITE_TIMEOUT_MS`) and lets the browser draw a frame in between. Drawing a
full screen of a large pane takes much longer than that (100 to 200 ms at
3840x2160 with software rendering), so under heavy output the parser gets a
small part of the time and the pane falls far behind the program.

The change: a slice lasts 100 ms while more than 128 KiB are waiting to be
parsed, and 12 ms otherwise (normal output never has that much waiting, so
nothing changes for it).

Original (twice in the function):

    performance.now()-i>=12

Patched: the function starts with

    const i=e||performance.now(),B=this._pendingData>131072?100:12;

and both comparisons read

    performance.now()-i>=B

It works together with the flow control of the terminal pane (`ui/term.js`,
`pty_ack` and `FLOW_HIGH` in `src-tauri/src/main.rs`), which keeps at most
4 MiB waiting in the page: measured at 3840x2160 with software rendering, a
program printing 19 MB/s for 4 s (78 MB) was fully shown 17.7 s after it
ended with 12 ms slices, 2.7 s with 50 ms, 1.1 s with 100 ms.
