# Building and running on Linux and macOS

Development happens on Windows, so these paths are the least exercised. If
something here is wrong, it is wrong because nobody had run it yet - please
correct it rather than working around it.

## Which build do you want?

There are two:

| Command | What you get |
|---|---|
| `cargo build --release` | The **GUI** - the same window on all three platforms, or none with `--headless`. |
| `cargo build --release --no-default-features` | **Headless** only - no window code at all, controlled through the web interface. |

The original Win32 front end was removed in v0.2.0, once the Slint one reached
parity; it is in the history if you need it.

## Prerequisites

Both platforms need a Rust toolchain (1.85 or newer - the crate is edition
2024) and, because `aws-lc-sys` compiles native code for SHA-1:

- **cmake**
- a C compiler

That is the whole list. There is no OpenSSL and no `libssl-dev` to hunt for:
TLS is rustls throughout, and the settings database is encrypted in pure Rust
with XChaCha20-Poly1305 over the whole file rather than with SQLCipher, which
would have meant linking OpenSSL and building it with Perl for that one
feature. See `src/core/dbkey.rs` for why sealing the whole file is the right
shape for a database this size, and what it would take to revisit that.

### Linux

Debian/Ubuntu, for the GUI build:

    sudo apt install build-essential cmake pkg-config libfontconfig1-dev

The headless build needs less than that - no fontconfig - but the list above
covers both.

At runtime the GUI wants a Wayland or X11 session, and the **Add torrent**
picker goes through the XDG desktop portal (`xdg-desktop-portal` plus a backend
such as `xdg-desktop-portal-gtk` or `-kde`). That is deliberate: rfd's default
Linux backend is GTK3, and dragging GTK in to show one Open dialog is not worth
it. If the picker does nothing, a missing portal service is the first suspect.

### macOS

    xcode-select --install     # C compiler
    brew install cmake

## Running in a VM or emulator without GPU acceleration

**This is the important one.** Slint renders through OpenGL (femtovg) by
default. A VM without 3D acceleration will fail to start the window, usually
with a message about creating a GL context.

Both renderers are compiled in, so the fix needs no rebuild:

    SLINT_BACKEND=software ./nanotorrent

`sw` and `winit-software` are accepted too. It is slower and entirely usable
for checking that the UI lays out, draws and responds correctly - which is what
a VM is for.

## What is worth checking

The GUI is mid-port, so the interesting question is not "is it finished" but
"does anything platform-specific break":

- Does the window open at all, and does the list populate from a real session?
- Menu bar: on macOS Slint puts it in the **system** menu bar at the top of the
  screen rather than in the window. That is expected.
- Right-click context menu, ctrl/shift multi-select in the list.
- File > Add torrent - the native picker, and on Linux the portal question above.
- Data goes to `$XDG_DATA_HOME/nanotorrent` (default `~/.local/share`) on Linux
  and `~/Library/Application Support/NanoTorrent` on macOS. If it lands next to
  the executable instead, portable mode has been triggered by mistake - check
  for a stray `portable.txt`.

Known gaps, so they are not reported as platform bugs: Preferences, About and
Create torrent are not ported; the Files, Peers and Trackers tabs are
placeholders; sorting has no comparators; there is no tray icon; and the
context menu takes a second right-click to move to another row.

## Headless, with the web interface

Useful on a machine with no display at all:

    cargo build --release --no-default-features
    ./nanotorrent --webui on
    printf 'your-password' | ./nanotorrent --set-web-password
    ./nanotorrent

Then browse to `https://127.0.0.1:8443` and accept the self-signed certificate;
its SHA-256 fingerprint is printed to the log so it can be checked rather than
clicked through. `--set web-bind 0.0.0.0` exposes it to the LAN, and
the server refuses to serve plaintext off loopback.

## Verified on Ubuntu 24.04 (WSL2)

Built and run on 2026-08-23 against Ubuntu 24.04 under WSL2 with WSLg:

- `cargo build --release` — clean, ~5 min cold.
- `cargo test --release` — 87 passed. **A count from that day, not a target.**
  The suite grows; on Windows it is 333 passed and 7 ignored as of 2026-09-14.
  Several tests are `#[cfg(windows)]`, so the two platforms will never agree on
  the number — compare against what your own run reports, not against either
  figure written here.
- The GUI opens through WSLg and the session works: DHT reached ~100 nodes.

No `sudo` was needed - `gcc`, `make`, `cmake`, `pkg-config` and the
`fontconfig` / `xkbcommon` / `wayland` dev files were already present. Only
`rustup` had to be installed, into `$HOME`.

Expected on a bare WSLg session:

```
Slint: Failed to create system tray icon: 0
```

There is no StatusNotifierItem host, so there is nowhere to put a tray icon.
The app logs it and carries on without one, which is the intended fallback.

## Test coverage

With [`cargo-llvm-cov`](https://github.com/taiki-e/cargo-llvm-cov)
(`rustup component add llvm-tools-preview`, `cargo install cargo-llvm-cov`):

```
cargo llvm-cov clean --workspace
cargo llvm-cov --no-report --no-fail-fast
cargo llvm-cov --no-report --bin nanotorrent-gui -- --ignored window_screenshots
cargo llvm-cov report --summary-only --ignore-filename-regex '(vendor/|\.cargo/registry)'
```

The second run adds what the screenshot script reaches, which is most of the
window code no unit test does. `report --html` writes a browsable copy to
`target/llvm-cov/html`.

## Tests that need more than `cargo test`

`cargo test` alone already drives the desktop window
(`src/ui_slint/behaviour.rs`, offscreen, native file pickers answered by the
test), the web and qBittorrent APIs over a real session
(`src/webui/endpoint_tests.rs`), the plugin host, and the program itself
as a process (`tests/cli.rs`, a portable copy in a temp folder). Three more
are ignored because they need something outside the tree:

```
# the web page in a real browser: headless Firefox, fresh profile
cargo test the_web_page_works_in_a_real_browser -- --ignored

# a magnet copied in another program fills Add magnet, under Wayland and
# under X11 - inside a nested `kwin_wayland --virtual`, so neither the
# screen nor your clipboard is touched
tools/desktop-clipboard-test.sh
```

and `window_screenshots`, below. On Windows the clipboard pair runs as is
(`NT_CLIPBOARD_DESKTOP=1 cargo test a_magnet_copied_in_another_program -- --ignored`)
from an interactive session; it does use the real clipboard there.

### Against other clients: the swarm lab

`tools/swarm-lab/lab.sh` puts two headless NanoTorrents - one behind a NAT
router - in a swarm with qBittorrent (libtorrent 2.1), Transmission 4 and two
scripted libtorrent 2.0.11 peers, on Docker networks with no way out, each
link given delay, jitter, loss and a rate cap:

```
tools/swarm-lab/lab.sh up        # build, stage, start; ~700 MB of images the first time
tools/swarm-lab/lab.sh run       # every scenario, from an empty swarm (or: run A D H)
tools/swarm-lab/lab.sh down      # stop, delete what it wrote, remove the images it pulled
```

A hybrid magnet in a mixed swarm with NAT and churn, v2-only and v1
torrents, a corrupt peer found with v2 block hashes, required encryption and
uTP switched on live, PEX in both directions, DHT with no tracker, and UPnP,
NAT-PMP and PCP each opening the NAT router (a scripted gateway, `igd.py`, on
the router), an IGDv2 router as well, and PCP and UPnP opening its IPv6
firewall;
`tools/swarm-lab/run.py` says what each checks. It needs Linux, Docker with
Compose, `patchelf` and `strip`, and stages everything in
`target/swarm-lab`. It found the one-file-folder layout bug (engine patch
0036) and that no libtorrent-based client ever took a peer from
NanoTorrent's PEX (0037). A full run takes about 15 minutes. It cannot hang: a
wait in which no client's progress moves for 150 seconds stops and says who
the tracker holds, and the whole run is capped at `LAB_TIMEOUT` seconds
(default 4800).

`a_hybrid_magnet_trades_layers_with_libtorrent` is the quicker check on
v2 interop alone: libtorrent from a Python venv, over loopback, no Docker
(`tools/libtorrent-hybrid-peer.py` says how).

### In a VM

`src/core/vm_tests.rs` does for real what the other tests only record:
shows a finished-download notification, registers `.torrent` and `magnet:`
with Windows, and installs and updates a plugin and runs the update check over
https against a server whose CA the system trusts. They change the machine
they run on, so they are for a throwaway VM, run from its signed-in desktop
session, and need `NT_REAL_DESKTOP=1` besides `--ignored`.

1. Make a CA and a `localhost` certificate it signs (`server.pem`,
   `server.key`), plus `untrusted.pem`/`untrusted.key` from a second CA that
   is NOT installed. Put the four in a folder and point `NT_TLS_DIR` at it.
2. Trust the first CA: `/usr/local/share/ca-certificates/` and
   `update-ca-certificates` on Debian/Ubuntu, `certutil -addstore Root ca.pem`
   on Windows.
3. `NT_REAL_DESKTOP=1 NT_TLS_DIR=... cargo test vm_tests -- --ignored --nocapture`.
   On Linux, `dbus-monitor --session "member='Notify'"` alongside shows the
   notification arriving; on Windows the test finds it in the notification
   database itself.
4. On Windows, `AssocQueryString` for `.torrent` and `magnet` should now name
   the test binary. Delete `HKCU\Software\Classes\{.torrent,magnet,NanoTorrent.Torrent,NanoTorrent.Magnet}`,
   `HKCU\Software\NanoTorrent` and the `NanoTorrent` value under
   `HKCU\Software\RegisteredApplications` afterwards (export them first if the
   VM had its own).

Run the clipboard pair in a GNOME VM too, from its signed-in session
(`NT_CLIPBOARD_DESKTOP=1 cargo test a_magnet_copied_in_another_program -- --ignored`,
with `WAYLAND_DISPLAY` set, then `DISPLAY` for Xwayland, then in an "on Xorg"
session). The nested KWin is not enough: KWin tells a program what is on the
clipboard whenever it starts listening, GNOME only as focus arrives, and a
first Add magnet that came up empty on GNOME passed there.

Start-at-login is checked with the real program rather than a test: a portable
copy, `--set start-with-system true`, started once, then a reboot - it should
be running with `--autostart` after the automatic sign-in.

## Screenshotting a dialog

### Every window, offscreen

```
cargo test window_screenshots -- --ignored
```

writes `images/tests/*.png`: the main window in light and dark, each details
tab, each menu, the context menu, and every dialog the menus open, the
Preferences tabs one by one, the Search window, the import dialogs, and
everything a plugin can add - a real Lua plugin loaded by the real host,
with its column, menus, status-bar text, details section and own window
(`src/ui_slint/shots.rs`). It runs the real
program against a scratch session with three torrents in it, on a Slint
platform of its own that draws each window into memory with the software
renderer - no OS window is created, so it neither takes the screen nor moves
the mouse, and can run while you work. Ignored by default because it writes
into the tree. What it cannot show: the title bar (the OS draws it), native
file pickers, and dialogs in the dark theme (they follow the system scheme).

On all three platforms at once: Actions ▸ Visual check ▸ Run workflow
(`.github/workflows/visual.yml`), which also runs by
itself on any push that changes that file. Each platform's artifact, `visual-<OS>`,
holds this test's images plus the release build photographed on the runner's
real desktop in both themes. Artifacts expire after the `keep_days` input; a
run with `cleanup` ticked deletes every `visual-*` artifact straight away.

### One dialog, on screen (Windows)

Dialog layout is the one thing here that neither the compiler nor a unit test
can check. Two environment variables make it verifiable without driving the menus
by hand - they exist because getting the Preferences window to size correctly
took several blind attempts before it was checked visually.

```powershell
# open a dialog straight after startup: preferences | create | about
$env:NANOTORRENT_OPEN_DIALOG = "preferences"

# pretend the screen is this many logical pixels tall, to exercise the clamp
# and the scrollbar on a machine whose screen is perfectly big enough
$env:NANOTORRENT_SCREEN_LIMIT = "360"

Start-Process target\release\nanotorrent-gui.exe
tools\screenshot.ps1 -Title Preferences -PrintWindow -Out shot.png
```

`-PrintWindow` matters: the plain path reads screen pixels and captures
whatever is in front of the window.
