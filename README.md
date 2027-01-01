# <img src="res/app-256.png" alt="" width="42" align="top"> NanoTorrent

NanoTorrent is a tiny, hackable BitTorrent client for **Windows, Linux and
macOS** — a Rust 2024 port of
[PicoTorrent](https://github.com/picotorrent/picotorrent) by Viktor Elofsson.
It keeps the original's application structure, settings database and behaviour
while replacing the C++ / Rasterbar-libtorrent / wxWidgets stack with pure-Rust
building blocks.

Site: <https://www.nanotorrent.org>

> This port is built predominantly with AI assistance under human review — see
> [AI-DECLARATION.md](AI-DECLARATION.md).

| Aspect                | PicoTorrent (C++)               | NanoTorrent (Rust)                                   |
| --------------------- | ------------------------------- | ---------------------------------------------------- |
| BitTorrent engine     | Rasterbar-libtorrent            | [librqbit](https://crates.io/crates/librqbit) (vendored + patched) |
| GUI                   | wxWidgets (native Win32)        | [Slint](https://slint.dev) — one window on all three platforms |
| Platforms             | Windows                         | Windows, Linux, macOS (plus a headless build)        |
| Settings storage      | SQLite (`PicoTorrent.sqlite`)   | Same schema (`NanoTorrent.sqlite`)                   |
| Resume data           | libtorrent resume blobs in DB   | librqbit session persistence (JSON + `.bitv` mmap)   |
| Translations          | `lang/*.json` embedded in a DB  | Same `lang/*.json` compiled into the executable      |
| Single instance / IPC | Win32 mutex + `WM_COPYDATA`     | A lock file per profile, loopback TCP on a free port, and a per-profile token |
| Notifications         | tray balloons                   | Native desktop notifications on all three platforms, plus in-app toasts |
| Remote access         | —                               | Optional authenticated HTTPS web interface           |
| Logging               | boost::log to file              | `tracing` to file                                    |

An existing PicoTorrent install is never touched on its own. **File ▸
Migrate from ▸ PicoTorrent** brings its torrents, labels and (optionally)
settings across, leaving the original untouched.

## Screenshots

![NanoTorrent's main window](images/01-main-window-dark.webp)

The torrent list, the icon toolbar, and the details panel below it. Everything
here is drawn by Slint, so it is the same window on Windows, Linux and macOS.

|  |  |
| --- | --- |
| <img src="images/02-main-window-light.webp" alt="The light theme"> | <img src="images/03-details-files.webp" alt="The Files tab"> |
| **Light theme.** Follows the OS by default, or is pinned in Preferences. The toolbar glyphs are drawn rather than shipped as images, so one set works on both. | **Details ▸ Files.** Per-file size, progress and priority - Maximum, High, Normal or Skip, from a click on the cell or the right-click menu - as a tree for multi-file torrents. Peers and Trackers sit beside it. |
| <img src="images/04-preferences.webp" alt="Preferences"> | <img src="images/07-web-preferences.webp" alt="The web interface's Preferences drawer"> |
| **Preferences.** Ten tabs - General, Downloads, Speed, Queue and seeding, Connection, Proxy, Web interface, Plugins, Labels and filters, and Database - applied live on OK: the session is rebuilt rather than requiring a restart. The renderer is the exception and is marked as such. | **The same settings, remotely.** The web interface's drawer is generated from the command line's settings registry, so all three surfaces share one list and one validator. |
| <img src="images/05-web-interface-dark.webp" alt="The web interface, dark"> | <img src="images/06-web-interface-light.webp" alt="The web interface, light"> |
| **Web interface.** An authenticated HTTPS remote: add, watch, pause, resume, remove, set a location, order the queue, and a per-torrent panel for files, trackers, tags and share limits. | **It follows the theme too**, and renders in the configured language. |
| <img src="images/08-add-torrent.webp" alt="The Add torrent dialog"> |  |
| **Adding a torrent.** Where to save it, whether to start it or put it at the top of the queue, when to stop it, and the free space on that disk - then which files to include. |  |

<sub>The torrents shown are Linux distribution images, used as sample data.</sub>

## Installing

Download an installer from [Releases](https://github.com/Power2All/nanotorrent/releases),
or build one yourself:

| Platform | File | Built by |
| --- | --- | --- |
| Windows 10 / 11, 64-bit | `NanoTorrent-<ver>-Setup.exe` | NSIS — `installer/build-installer.bat` |
| Debian / Ubuntu | `nanotorrent-<ver>.deb` | `cargo deb` |
| Fedora / RHEL / openSUSE | `nanotorrent-<ver>.rpm` | `cargo generate-rpm` |
| Any Linux (glibc 2.35+) | `nanotorrent-<ver>-x86_64.AppImage` | `linuxdeploy` — one file, no install |
| macOS | `nanotorrent-<ver>.dmg` | `hdiutil`, from a hand-assembled `.app` |

Or install it with a package manager, which also keeps it up to date:

| Platform | Package manager | Command |
| --- | --- | --- |
| Windows | Winget | `winget install Power2All.NanoTorrent` |
| Windows | Scoop | `scoop bucket add nanotorrent https://github.com/Power2All/scoop-nanotorrent`<br>`scoop install nanotorrent/nanotorrent` |
| macOS (Apple Silicon) | Homebrew | `brew install --cask power2all/nanotorrent/nanotorrent` |

- **Winget** runs the same installer as the download above, so it asks for
  administrator rights and claims `.torrent` files and magnet links.
- **Scoop** unpacks the installer into Scoop's folder without running it: no
  administrator rights, nothing in Program Files, and `.torrent` files and
  magnet links stay with whatever had them. Preferences ▸ General ▸ *Set as
  default for .torrent files & magnet links* claims them.
- **Homebrew** installs `NanoTorrent.app` into `/Applications` and a
  `nanotorrent` command for the command-line options. The first launch needs
  right-click ▸ Open, as below.

The Scoop bucket and the Homebrew tap live in their own repositories,
[scoop-nanotorrent](https://github.com/Power2All/scoop-nanotorrent) and
[homebrew-nanotorrent](https://github.com/Power2All/homebrew-nanotorrent), and
pick up each new release by themselves. Winget is updated by the release
workflow; see [packaging/winget/README.md](packaging/winget/README.md).

There is also an **MSIX** for the Microsoft Store — `installer/build-msix.ps1`
builds it, and a GitHub release can publish it automatically. See
[docs/MICROSOFT-STORE.md](docs/MICROSOFT-STORE.md), which also covers what
changes when the app runs packaged.

The macOS bundle is unsigned and unnotarised, so Gatekeeper asks on first
launch (right-click ▸ Open). The Linux packages install the binary, a desktop
entry and an icon; the `.deb` targets glibc 2.35 or newer (Ubuntu 22.04+).

The AppImage needs no installation - `chmod +x` it and run. It bundles its
libraries but not glibc, so it needs 2.35 or newer too. For a desktop entry and
icon, run it once with `--appimage-integrate`, or use the `.deb`/`.rpm`.

### Portable mode

By default the profile (settings, torrents, session state, logs) lives in the
user's profile folder: `%LOCALAPPDATA%\NanoTorrent` on Windows,
`~/.local/share/nanotorrent` on Linux, `~/Library/Application Support/NanoTorrent`
on macOS. A portable copy keeps it in its own folder instead, so the whole thing
can live on a USB stick or be moved as one folder.

```
nanotorrent --portable
```

This writes a `portable.txt` beside the program and starts. Every later start
then stays portable, however it starts: a shortcut, a magnet link clicked in a
browser, a `.torrent` opened from the file manager, or the autostart entry. A
flag that only lasted one run would lose all of those. Delete `portable.txt` to
go back; the profile in that folder is left as it is. Creating the file by hand
does the same thing, and `NANOTORRENT_PORTABLE=1` makes a single run portable.

"Beside the program" means:

- **Windows:** the folder `nanotorrent-gui.exe` is in.
- **AppImage:** the folder the `.AppImage` file is in, not the temporary mount
  it runs from.
- **macOS:** the folder the `.app` is in, not inside the bundle.

The folder has to be writable, so a copy under Program Files cannot be made
portable, and the Microsoft Store version cannot either. `--portable` says so
rather than quietly using the normal profile.

The first time a portable copy starts on a machine that already has a normal
profile, it asks whether to copy that profile across or start fresh. It asks
once. The original is never changed. An encrypted profile is copied
*unencrypted*: its key is tied to the Windows account, so an encrypted copy
would open on this machine only. For the same reason a portable copy on Windows
does not suggest encrypting its database.

A portable copy has its own single-instance channel, so it can run alongside the
installed one. A torrent or magnet opened through a copy goes to that copy's
window, not the other one's. That channel is the `instance.lock` and
`instance.port` files in the copy's folder (the installed profile has its own
pair in its folder since 0.5.2); the lock is let go when the copy
exits or crashes, so leftover files mean nothing. Beside them is
`instance.token`, readable only by you: a copy handing over a torrent has to
send it, so another account on the same machine cannot. Two copies running at once each need their own
listening port (Preferences ▸ Connection), since both default to 6881.

### Headless mode

The same program runs without a window:

```
nanotorrent --headless [FILE|MAGNET]...
```

Torrents download and seed as they would with the window open, from the same
profile, and the web interface is the way in - turn it on first with
`--set-web-password` and `--webui on`, or the run says that nothing can reach
it. Settings can still be changed from the command line
(`--set`, including the `web-*` ones); like any change made that way, they apply at the next
start. The queue limits (active downloads, seeds and torrents) apply as they
do with the window. Plugins run too; their windows appear in the web interface
only.

It stops cleanly - saving every torrent's state, so nothing is rechecked on the
next start - on Ctrl-C, on SIGTERM or SIGHUP (so `systemctl stop` and closing
the terminal both work), and on Windows on Ctrl-Break or the console window
closing. Killing the process skips that.

The log goes to the console (stderr) as well as to the log file, so a terminal
shows what it is doing and a service manager such as journald collects it.
What it prints on stdout is the short version: each torrent added, finished or
refused. How much is logged is set per run with `--log-level`, in either mode:

| `--log-level` | Logs |
| --- | --- |
| *(not given)* | NanoTorrent at debug, everything else at info |
| `error`, `warn`, `info` | that level, for everything |
| `debug`, `trace` | NanoTorrent at that level, everything else at info |
| `info,librqbit=debug` | anything with `=` or `,` is a filter in `RUST_LOG`'s syntax |

`RUST_LOG` still works as well; the flag wins when both are set. A misspelt
level is refused rather than quietly logging nothing.

The DHT starts from the nodes it saved last time (`dht.json` in the profile)
and, on every start, asks the public routers `dht.transmissionbt.com:6881`,
`dht.libtorrent.org:25401` and `dht.gbitt.info:6881` for more.
On a network that cannot reach the public DHT routers - a private network, or
a test lab - `NANOTORRENT_DHT_BOOTSTRAP=host:port[,host:port...]` names the
nodes to join through instead. It applies to the window as well. Those
nodes have to know others already: the DHT keeps the nodes an answer names,
not the node that answered, so joining through one that knows nobody leaves
NanoTorrent with no DHT nodes at all.

- **Windows:** run it as `nanotorrent --headless` from a terminal. That is the
  console launcher, which holds the prompt until NanoTorrent has stopped.
  `nanotorrent-gui.exe --headless` works too, but started from a shortcut or a
  scheduled task it has no console to send Ctrl-C to, and Task Manager is the
  unclean exit.
- **Linux:** the AppImage takes the flag as it is
  (`./nanotorrent-<version>-x86_64.AppImage --headless`). It still needs the libraries the window would, so on a machine
  with no desktop at all the [headless build](#building) is the smaller choice.
- **macOS:** run the binary inside the bundle,
  `/Applications/NanoTorrent.app/Contents/MacOS/nanotorrent --headless`.

Only one NanoTorrent runs per profile. Started while one is already running,
`--headless` says so and exits; a later launch of the window, or a torrent or
magnet opened while a headless run is going, is handed to that run and added
without a dialog. A file named with a relative path is handed over as a full
one, so it is found whatever folder the running copy was started from.

### Rendering

NanoTorrent draws on the CPU, on every platform, on purpose. It sets
`SLINT_BACKEND=winit-skia-software` at startup: Skia's software rasteriser. A
torrent client sits in the background for days repainting a list of rows about
once a second, and holding a GPU context open for that is a cost with nothing
to show for it.

The `-software` suffix is the whole point. Plain `winit-skia` asks Skia for its
best surface and takes the GPU when there is one — and when there is no working
OpenGL it does not fall back quietly, it loads Vulkan and every driver on the
machine instead.

Drawing on the CPU also means it starts where there is no GPU at all: a
container, a headless CI runner, a VM with no driver.

The GPU is opt-in: Preferences ▸ General ▸ Renderer, `--set renderer gpu`, or
`--renderer gpu` for one run (`--renderer cpu` forces the CPU the same way).
That selects plain `winit-skia` with `WGPU_POWER_PREF=low`, so a machine with
two GPUs uses the integrated one, and Skia falls back to its software
rasteriser by itself when no GPU surface comes up. Either way Slint only draws
when something changed, so the GPU sits idle between the once-a-second list
updates. `SLINT_BACKEND` overrides all of it — `winit-skia`, `winit-femtovg`
and `winit-software` are all still there.

Some graphics drivers crash creating the GPU surface, before any window is up.
A start on the GPU leaves a `renderer-gpu.trial` file in the profile, removed a
few seconds after the main window is shown or at an ordinary exit; finding it
at the next start
means that start died, so the setting goes back to `cpu` and the log says why.

## Building

Requires Rust 1.85+ (edition 2024), a C compiler and **cmake**. The last two
are for `aws-lc-sys`, which librqbit hashes pieces with, and for the bundled
SQLite — not for anything this project writes.

There is no OpenSSL and no Perl. Database encryption is pure Rust
(XChaCha20-Poly1305 over the whole settings file, see `src/core/dbkey.rs`), and
TLS is rustls throughout.

```
cargo build --release
```

There are two configurations:

| Command | What you get |
| --- | --- |
| `cargo build --release` | The GUI — the same window on all three platforms, or none with `--headless`. |
| `cargo build --release --no-default-features` | Headless only — no window code at all, driven through the web interface. |

Linux additionally needs `libfontconfig1-dev`; see
[docs/BUILDING.md](docs/BUILDING.md) for the full Linux/macOS notes.

The binary ships standalone: every `lang/*.json` file is compiled in by
`build.rs`, so no folder needs to travel with it. A `lang/` folder next to the
executable still takes precedence per locale, which is the quickest way to edit
a translation without rebuilding.

Country flags for the peers list live in `res/flags` (252 public-domain 32x24
PNGs from flagpedia.net — see `res/flags/SOURCE.md`) and are embedded the same
way; refresh them with `tools/update-flags.ps1`.

The engine is vendored: `vendor/librqbit`, `vendor/librqbit-tracker-comms`,
`vendor/librqbit-peer-protocol`, `vendor/librqbit-upnp` and
`vendor/librqbit-dualstack-sockets` are the published crates.io sources plus a
small stack of mostly visibility-only patches, wired in via
`[patch.crates-io]`. The four sibling crates are vendored because some
features reach past librqbit itself — per-tracker announce stats, the BEP 52
hash messages and PEX, UPnP leasing UDP, and two Windows socket fixes. See
`vendor/librqbit/PATCHES.md`; `build.rs` verifies the patches are present and
fails with instructions if a re-vendor dropped one. Re-vendor with
`tools/update-librqbit.ps1`.

## What's included

- **Session** — DHT (persisted routing table), UDP trackers, listen port,
  `-NT-` Azureus-style (or random, in anonymous mode) peer id and a matching
  `NanoTorrent <version>` in the BEP 10 handshake — the string other clients
  show in their Client column — up/down rate
  limits, SOCKS proxy with per-scope toggles (peers / trackers / hostnames),
  fast-resume across restarts. Settings are applied **live** — Preferences ▸ OK
  rebuilds the session, no restart needed.
- **MSE / PE encryption** — both outgoing and incoming, RC4, require-encryption
  toggles (`src/bittorrent/mse.rs`, injected through a vendored transform seam).
- **libtorrent tuning knobs** — every setting PicoTorrent exposed that can
  function against librqbit: active-download/seed/overall limits, PeX toggle,
  anonymous mode, proxy scoping. Ones with no librqbit mechanism are documented
  as no-ops. The active limits are enforced on a one-second tick: the window's
  refresh, or a timer of its own in a headless run.
- **Plugins in the web interface** - a plugin's window is state held by the
  plugin host, not by the desktop window, so the browser renders the same
  surface from the same data: `GET /api/plugins`, `GET /api/plugins/{name}`,
  and `POST /api/plugins/{name}/event` for a click. A plugin written
  for the desktop appears in the browser unchanged and needs no extra
  permission — it is still `ui`, still the same fixed shape (an optional upper
  list, a main list, a text field, some buttons), so a plugin cannot draw
  arbitrary markup at a remote viewer. Verified end to end: the shipped
  `rss.rhai`, driven entirely over HTTP, adds a feed and lists its items.
  What plugins add to the main view - torrent-menu items, a status line, a
  column, whether there is a details tab or a search engine - arrives with
  each `/api/events` snapshot; the rest is `GET /api/plugins/details/{hash}`,
  `POST /api/plugins/install` and `/api/plugins/update`, and the search
  routes `GET /api/search/engines`, `POST /api/search`,
  `GET /api/search/{id}`, `POST /api/search/{id}/stop` and
  `POST /api/search/download`.
- **Web interface brute-force lockout** - configurable in Preferences ▸ Web
  interface, from the browser's own settings drawer, and via
  `--set web-auth-max-failures|web-auth-window|web-auth-block`. Counts failed
  logins **per address** — so nobody can lock the owner out by hammering it —
  and refuses that address with `429` and a `Retry-After` once it trips.
  Default: 5 failures within 60 seconds, then blocked for an hour. Zero
  attempts disables it. The counting window and the block are separate
  settings, because one number for both forces a choice between a long lockout
  and a long memory for stray typos. Note that while blocked, even the correct
  password is refused: the credentials are not looked at at all, which is what
  makes the limit meaningful.
- **Torrent path-escape guard** - a `.torrent` whose filename carries a drive
  prefix (`C:evil.txt`) passes librqbit's traversal check, which only looks for
  `..` and separators, and then discards the save folder entirely on Windows,
  because `PathBuf::push` replaces the buffer when the pushed path has a
  prefix. Demonstrated writing outside the download directory, into the
  process's working directory — next to a portable install, a DLL-planting
  primitive. Engine patch 0015 refuses any relative path whose components are
  not all `Component::Normal`, at the storage layer, so it covers magnets too.
- **Strict network mode ("stop rather than leak")** - optional, off by default.
  Binding to a VPN interface or pointing at a SOCKS proxy is a *preference* on
  its own: the components that cannot honour it carry on regardless, and on a
  torrent client those are the loudest ones. DHT and uTP are UDP and neither has
  any proxy code; local peer discovery is LAN multicast; UPnP, NAT-PMP and
  PCP talk to the router. Strict mode switches off whatever the chosen protection cannot cover,
  refuses to start when the named interface is not present, and pauses every
  torrent if that interface disappears while running. What it does **not**
  promise: it is not a firewall. It stops this client from talking around the
  tunnel; it cannot stop anything else on the machine, and it cannot prove the
  proxy is where it claims to be. Decision logic in `src/core/netguard.rs`.
  On Windows the interface is applied by binding its address rather than the
  device (there is no `SO_BINDTODEVICE`; engine patch 0014), which the strong
  host model makes a real restriction - at the cost of being IPv4-only, since
  one socket carries one address.
- **Low-disk guard** - pause everything when free space on the default save
  path drops below a percentage of the volume. librqbit has no such mechanism,
  so this is checked here every 30s. Off by default; 5% when enabled.
- **Rename** - a torrent can be given a name of its own (right-click ▸
  Rename, the web interface's pencil, or qBittorrent's `torrents/rename`),
  stored as `torrent.display_name`; the metadata, info hash and file paths are
  untouched. A multi-file torrent's folder can be renamed with it, only when
  that folder is the torrent's own - named after it, or holding nothing but
  its files (so a shared folder Set Location pointed it at is never renamed;
  and one renamed once stays renameable): the torrent is forgotten (so nothing
  holds a file open - Windows refuses to rename otherwise), the folder is
  renamed, and the torrent is re-added at whichever folder now has the data and
  verified in place, still paused if it was. If the OS refuses, the error is
  shown with a choice of keeping the new name or going back.
- **Start at login** - Preferences ▸ General, or `--set start-with-system` and
  `--set startup-window normal|minimized|tray`. The setting is the source of
  truth and the login item is written or removed to match it at every start
  and save: an HKCU `Run` value on Windows, `~/.config/autostart` on Linux, a
  LaunchAgent on macOS. It runs the program with `--autostart`; only that start
  honours `startup-window`, and `tray` falls back to minimized when there is no
  tray icon to come back from. Not available in the Store (MSIX) build, which
  would need a manifest `StartupTask`.
- **Window size and position** are saved on exit and restored at start, unless
  no monitor shows the title bar any more (Windows), in which case only the size
  comes back. `--reset-window` ignores the saved geometry for one start.
- **Settings database** — the exact original migration SQL (incl. the custom
  `get_known_folder_path()` / `get_user_default_ui_language()` SQLite
  functions); a pre-existing PicoTorrent DB migrates cleanly.
- **Main window** — torrent list with PicoTorrent's 16 columns plus the
  Downloaded and Uploaded totals (kept across restarts), a **rendered progress
  bar** in the Progress column, click-to-sort (double-click a header for the
  default order again), multi-select, context menu
  (pause/resume, remove with/without files, force recheck, move storage,
  **set location** — for data you moved yourself, see below —
  labels, copy info hash / magnet, open in file manager). **Ctrl+A** selects
  everything the current filter shows; **Delete** asks whether to remove the
  selection with or without its data. Paused torrents blank their live columns.
  **File ▸ Resume all / Pause all** (also in the tray icon's menu) act on the
  whole list; Resume all leaves queued torrents to the queue.
  Column widths follow the language, so a longer translation still fits, and
  they are **resizable and remembered**: drag a header's edge, double-click it
  to fit that one column to its contents, or right-click a header for **Reset
  width of columns**, which fits them all at once. A fit always covers the
  header as well as the cells, so no translation can clip its own caption.
  Columns can be **moved**: drag a header, or right-click it for **Move column
  left / right** and **Reset order of columns**; the order is remembered.
  View ▸ Details panel / Status bar / Console are ticked when shown. Progress
  never rounds up: a torrent one piece short reads 99.9%, not a full bar over
  a Downloading status.
- **Text colours by state** — as qBittorrent's "Use different text colours
  for torrent states": a torrent's row is green while downloading, blue while
  seeding, grey when stopped and purple once finished, with a glyph in front
  of its name in the same colour (arrows, a square, a tick, an hourglass while
  checking, "!" on an error). On by default. Preferences ▸ General turns the
  text colour off - the glyph stays - and sets each state's colour; an empty
  one is the built-in shade, which has a light and a dark version. The
  progress bars and the selected row's background have a colour of their own
  there too (the bars are blue, the selection is the desktop's), and the text
  on a selected row can be **outlined**, **shadowed**, or both, so it keeps its
  state colour on any selection rather than giving way to plain text. Two
  example rows under the settings show the result before Ok. The web
  interface follows the same settings.
- **Toolbar** — icon-only buttons above the list for add magnet, add torrent,
  remove, start and stop, and Preferences, each in its own colour. The three
  that act on a selection grey themselves out without one. The glyphs are drawn
  from Slint primitives rather than shipped as images, so one set works on both
  palettes and there is no light/dark pair of PNGs to keep in step. To their
  right sit two **live speed charts**, one for download and one for upload,
  each holding the last minute. Each scales to its own busiest moment rather
  than to a shared one, so a trickle of upload beside a saturated download is
  still a shape and not a flat line; each carries its own peak in its tooltip,
  because that is what makes a full-height line mean something. Drag either to
  resize it, double-click to put it back, and both widths are remembered.
- **Details tabs** — Overview (with a piece-availability bar), Files (per-file
  include toggles), Peers (with GeoIP country **and its flag**, sorted by a
  click on any column header, by value), and
  **Trackers** grouped into announce tiers with per-tracker
  seeds/leeches/fails/next-announce plus DHT/LSD/PeX source rows. A hybrid
  announces to two swarms and gets a section for each, listed separately
  rather than added together — a client that speaks both announces to both,
  so summing them would count it twice. Any value that is too long to fit
  shows in full on hover, and a click copies it.
  Overview labels the info hash by what the torrent actually carries — a v1
  torrent shows **Info hash**, a hybrid shows **Info hash (v1)** and **Info
  hash (v2)** — read from the torrent's own info dictionary, because librqbit
  reports only the v1 id and a hybrid is otherwise indistinguishable from a
  plain v1 torrent.

  Every dialog now sizes itself to the screen: one whose content is taller
  than the monitor is capped to what fits and scrolls the remainder, instead
  of extending past the bottom edge with its buttons out of reach.

  Files, Peers and Trackers have the same resizable, remembered columns as the
  torrent list, each with their own saved widths and their own horizontal
  scrollbar. The Overview's divider is draggable too, and **sizes itself to
  the window**: its right half takes exactly the width its content needs -
  a v2 info hash is 64 characters that mean nothing truncated - and the left
  half, which holds the name and save path, absorbs the rest. It re-fits when
  the window is resized and when a different torrent is selected, but not
  while you are reading it, so a divider you drag by hand stays where you put
  it. The panel's height and the divider position are both remembered.
- **Add flows** — Add torrent(s): pick any number of `.torrent` files and they
  arrive in **one dialog**, listed down the side behind a draggable divider -
  long names need the room - with each one's file tree shown as you select it.
  The divider's position is remembered. File selection is per torrent; save
  path and start apply to the batch. Add magnet opens the same dialog **at
  once** and fetches the metadata while it is up: the real file list fills in
  when it arrives, and Add does not wait for it - a magnet added without it is
  listed as **Downloading metadata** until a peer sends it, as in qBittorrent,
  and keeps waiting across a restart. So does a
  magnet opened from a browser, the shell or a second instance, which is the
  point: a magnet clicked outside the application gets the same say over save
  path and file selection as one typed into the dialog. `.torrent` files
  **dropped on the window** take the same route, several at once into one
  dialog - on Windows, macOS and X11; winit 0.30 does not report drops on
  Wayland, so there they do nothing. The web interface takes drops in any
  browser. Preferences ▸ **Skip
  "Add torrent" dialog** turns the dialog off for both kinds. Every add reports
  back: how many were added, and how many were already in the list rather than
  silently doing nothing. Each file can be given its **priority** before the
  torrent is added - Skip, Normal, High or Maximum, from the priority column
  or a right-click on the file - and Skip is the same setting as the file's
  checkbox. The web interface's Add dialog offers the same.
- **Torrent creation** — BitTorrent v1, v2 and hybrid (BEP 52), with tracker /
  comment / private options.
- **Web interface** — an optional authenticated HTTPS remote: session and
  torrent listings, add / pause / resume / recheck / remove / move / set
  location / label, **queue order** (top / up / down / bottom, on a multiple
  selection, in the order that keeps it together) and the **alternative speed
  limits** switch, latched in the toolbar the way the desktop's turtle is and
  read back from the server so a schedule turning them on lights it too. A
  **per-torrent panel** behind each row's Details button carries the file list
  with its priorities (skip / normal / high / maximum), the Trackers tab as
  data — tiers, DHT/LSD/PeX status with their real peer counts, and add / edit
  by URL / remove — this torrent's tags, its own ratio and seeding-time limits
  (with "use the global setting" and "no limit" kept distinct, as the nullable
  columns keep them), and Force reannounce. There is also a
  **Preferences drawer** behind the hamburger (every setting the desktop dialog
  offers, grouped the same way, rendered from `GET /api/settings` and written
  through `POST /api/settings`; **Save changes** writes them, calls
  `POST /api/settings/apply` to rebuild the session the way Preferences ▸ OK
  does, and reloads the page), and
  a save-path browser. Adding takes several at once — magnet links one per
  line, or a multi-file `.torrent` picker — and `POST /api/torrents/inspect`
  reads them server-side so the remote shows the same name, size and file tree
  the desktop dialog does, with the same per-file checkboxes. It reuses the
  desktop's own parser, so the two cannot disagree about a torrent's file
  order (which `only_files` indexes by). Argon2id password hashing, HTTP Basic
  over TLS
  (self-signed by default, or bring your own certificate), and it refuses to
  listen off-loopback in plaintext. Repeated failed logins from one address are
  refused with a 429: Argon2 makes each guess expensive, but nothing else
  stopped a client simply trying forever. Preferences ▸ Web interface ▸
  **Advanced** exposes the HTTP server's own tuning — request / disconnect /
  shutdown timeouts, keep-alive, connection ceiling and rate, worker threads,
  maximum request body — each clamped on load, so nothing typed there can stop
  the interface coming up. Configurable from Preferences ▸ Web interface —
  pressing OK restarts it in place, and keeps the dialog open with the reason
  if it refuses to start — or from the command line, along with everything
  else (see below).
- **Notifications** — real desktop notifications on download-complete,
  switchable off in Preferences: Windows 11 toasts under a registered
  AppUserModelID, the D-Bus notification daemon on Linux, and Notification
  Center on macOS. Also a notification-area
  (tray) icon with close-to-tray prompt, shown for both the window's close
  button and File ▸ Exit. Hovering the tray icon reports the current transfer
  rates and how many torrents are actively seeding and downloading. In-app
  toasts cover everything that happens without a dialog - a failed add or a
  session error is **red** rather than the same blue as "Copied to clipboard",
  wraps to as many lines as the message needs, and stays up for five seconds,
  which is set by the longest thing a toast has to say rather than the
  shortest.
- **File associations** — register NanoTorrent for `.torrent` files and
  `magnet:` links from Preferences.
- **GeoIP & IP filter** — DB-IP country lookup for peers; eMule/PeerGuardian
  blocklists.
- **Import** — one-shot import of every torrent from an existing PicoTorrent
  database (File ▸ Import from PicoTorrent).
- **Filters** — the PQL query subset (`status = "downloading" and dl > 1kbps`),
  plus an optional console input.
- **Labels** — colors, save paths, per-torrent assignment, filtering,
  auto-apply. Both labels and filters are managed from Preferences ▸ Labels and
  filters, with the filter expression validated as you type.
- **Tags** — many per torrent, where a label is one. Assigned from the torrent's
  context menu and managed in Preferences; a torrent can be in several at once,
  which is the whole reason they exist beside labels.
- **Queue order** — move a torrent, or a whole selection, to the top, up, down
  or to the bottom, from the toolbar or the context menu. A multiple selection
  keeps its own order: moving each row to the top in turn would reverse them,
  so the list is walked backwards for Top and forwards for Bottom.
- **File priorities** — skip, normal, high or maximum, per file, from the Files
  tab. Skip is in the same scale rather than beside it, because that is what
  the engine already understands: a file at skip is left out of the download,
  which is the include toggle the tab has always had.
- **Share limits** — stop seeding at a ratio, after a number of minutes, or
  whichever comes first, then pause the torrent or remove it (with or without
  its files). Global in Preferences ▸ Queue and seeding, and overridable per
  torrent from its context menu, where "use the global setting" and "no limit"
  are kept apart rather than collapsed into one empty box.

  Off by default, deliberately: the inherited `libtorrent.share_ratio_limit`
  defaults to 200 (ratio 2.00, stored in hundredths), so without its own switch
  every upgraded profile would silently have started pausing torrents.
- **Alternative speed limits** — a second pair of rate limits and a switch,
  thrown by hand from the toolbar turtle or on a schedule (from, to, and which
  days). Kept separate from the main limits so turning them off restores
  exactly what was configured before, with no numbers to remember.
- **Watched folder** — a directory scanned for `.torrent` files, which are
  added and then renamed aside rather than deleted: the file is yours, and a
  scanner that eats its input is one wrong path away from clearing a folder
  somebody was keeping.
- **Folder layout** — a **single-file** torrent writes that file straight
  into the save path; one made from a **folder** gets a folder named after the
  torrent and keeps its own sub-paths inside it - even when that folder holds
  one file, as every other client does it. (A v2-only torrent has no such
  form: one file at its root is a single file, as libtorrent reads it.) A save path already named
  after the torrent is used as it is rather than nested inside itself, so
  picking the folder by hand and re-adding a torrent both land in the same
  place. The rule follows the torrent through the incomplete folder and the
  move on completion.
- **Incomplete folder** — download to one place, move to the save path on
  completion. Distinct from "move completed downloads", which moves *out* of
  the save path afterwards; this one keeps partial files off the destination
  disk entirely.
- **`.!nT` on incomplete files** — Preferences ▸ Downloads, off by default, as
  qBittorrent's "Append .!qB extension". A file still downloading is named
  `<name>.!nT` and gets its real name the moment it is complete, so nothing
  mistakes half a file for a whole one. Switching it either way renames every
  torrent's files at their next check, and a recheck that finds damage in a
  finished file gives it the suffix back. Open file, Move storage, Set
  location and the folder rename all find a file under either name.
- **Tracker editing** — add, edit or remove a torrent's announce URLs from the
  Trackers tab, in announce **tiers**, editing the URL in place. The changes go
  to the settings database rather than into the `.torrent`: the announce list
  sits outside the info dict, so replacing it changes nothing about the
  torrent's identity. Rows for torrents that are no longer in the list are
  cleaned up at startup.
- **Database encryption** — XChaCha20-Poly1305 over the whole settings file,
  with the key in DPAPI on Windows and a 0600 file elsewhere, so there is no
  password to type. Turned on and off from Preferences ▸ Database or the
  command line, and any change made outside NanoTorrent is detected rather than
  silently accepted. Also **export and import** of your settings, labels and
  filters as JSON — passwords and plugin grants deliberately left out. On the
  command line: `--database-status`, `--encrypt-database`,
  `--decrypt-database`, `--export-settings FILE` and `--import-settings FILE`;
  all but the status and the export write the database, so close NanoTorrent
  first.
- **Command line** — **every** preference the dialog offers is also settable
  without it: `--list-settings` prints all of them with their current values,
  units and accepted ranges, `--get NAME` reads one and `--set NAME VALUE`
  changes one. That covers rate limits, save path, queue limits, DHT/LSD/PEX,
  encryption, the proxy, the listen address and port, and the whole web
  interface including its Advanced tuning — which matters on a headless build,
  where there is no dialog at all. Values are validated and refused rather than
  clamped silently, and the names are the CLI's own: nothing there exposes the
  `libtorrent.` prefix half the stored keys still carry from PicoTorrent. The
  web-specific `--webui`, `--set-web-password` and `--webui-status` remain,
  as does `--plugins on|off`; every other web setting is a `--set web-*` name
  (`web-bind`, `web-port`, `web-username`, `web-tls-mode`, `web-cert`,
  `web-key`). `--benchmark [--quick] [FOLDER]` measures what this machine
  can keep up with: piece hashing with the engine's own SHA-1 on one core and
  on all of them, SHA-256 for v2 torrents, and disk write (flushed to the
  device) and read, ending with the download rate the slower of hashing and
  writing allows. **Help ▸
  Command line** shows the same text in a window for when there is no terminal
  at hand.

  `--help` is **translated**, in all 76 languages, and follows the language set
  in Preferences — in the terminal as well as in that window. Flag and setting
  names stay English, because they are what you type; only the prose around
  them changes. The descriptions live in the locale files rather than in the
  settings table, and a test fails the build if a setting is ever added without
  one.

  Windows ships **two** executables, the way Python ships `python.exe` and
  `pythonw.exe`. `nanotorrent-gui.exe` is the application; `nanotorrent-cli.exe`
  is a small console-subsystem launcher that forwards argv to it and waits.
  That split is not cosmetic: cmd and PowerShell decide whether to wait for a
  process from its PE subsystem field, before any of its code runs, and they
  never wait for a GUI binary — so `--help` used to return the prompt *before*
  printing, which looked like a hung command. Nothing inside a GUI binary can
  change that, so the name a shell resolves has to belong to a console program.
  The launcher is installed a second time as plain `nanotorrent.exe`, so the
  command this README and `--help` itself use is the one that works. It waits
  only for flag runs: opening a torrent returns the prompt immediately, and
  every shortcut, file association and the magnet handler points straight at
  `nanotorrent-gui.exe`, so an ordinary launch never opens a console. On Linux
  and macOS none of this applies — the GUI binary is simply installed as
  `nanotorrent`.
- **Plugins** — optional **Rhai or Lua** scripts in `<app data>/plugins/`
  (`*.rhai`, `*.lua`), loaded on their own thread, that react to session
  events (`on_session_start`, `on_torrent_added`, `on_torrent_completed`,
  `on_torrent_removed`, `on_torrent_duplicate`, `on_torrent_state`,
  `on_error`, `on_session_stop`), to an `on_tick` whose interval each plugin
  sets for itself, and to clicks in a window of their own, and drive the
  session back through the same verbs the web API exposes. The host functions
  are written once and handed to both languages, so a function, its arguments
  and the permission that gates it are the same in either. Rhai is pure Rust
  and takes its limits as constructor arguments; Lua 5.4 is vendored and runs
  in a sandbox built for it — no `io`, `os`, `package`, `load` or `debug`, a
  64 MB memory cap, and an instruction budget per call that `pcall` cannot
  catch its way out of. The engines and the compiled scripts never leave that
  thread, so a plugin that blocks or spins cannot stall the session, the UI or
  a web request.

  Beyond its own window, a plugin can add **text** to the main window and
  nothing else: items on the torrent list's right-click menu (handed every
  selected torrent) and on a file's, a line in the status bar, a section on
  the details panel's *Plugins* tab, and a column in the torrent list. It can
  have a say in **every add** before the engine sees it (`on_torrent_adding`:
  refuse it, or change its folder, label or paused state), and it can be a
  **search engine** in the Search window (*View ▸ Search…*, and the magnifier
  in the web interface), returning rows the window shows and adds from.
  Code shared between plugins goes in `plugins/lib/` and is reached by a bare
  name — `import "util"` in Rhai, `require("util")` in Lua — and nowhere else
  on the disk. Plugins install from a file or a URL in Preferences or the web
  interface, and *Check for updates* replaces one with the newer copy its
  `-- update:` header names when its `-- version:` is higher. None of that is
  qBittorrent's Python plugin format, on purpose; it is the same set of
  things a plugin can do, in the two languages NanoTorrent already runs.

  **Off by default**, and each script declares up front what it may reach:

  ```
  //! permissions: read, control, notify      (Rhai)
  -- permissions: read, control, notify       (Lua)
  ```

  Thirteen permissions — `read`, `control`, `add`, `labels`, `storage`,
  `remove`, `notify`, `network`, `data`, `ui`, `speed`, `search`, `execute` —
  deliberately coarse,
  because *"remove torrents and delete their files"* is a decision someone can
  actually make and a list of forty function names is not. `network` is the one
  that changes what the others mean: held together with `read` it turns "see
  your torrents" into "tell anyone about your torrents", which is why approval
  is asked for the whole set at once rather than a line at a time. `execute` is
  the largest and reads last: it starts programs as you, and it is bounded by
  your account and nothing else. Every use of it is logged with the program and
  its arguments before the process starts. The header is read from the source text **without
  running the script**, since the whole point is knowing what it wants before
  any of it executes; only the leading comment block counts, so a
  `permissions:` line further down or inside a string cannot quietly widen the
  request.

  Enforcement is by construction, not by checking: each plugin gets **its own
  engine or Lua state**, holding only the functions it was granted. Reaching
  past the grant fails at the call site, so there is no way to probe for what sits
  behind a permission the script does not hold. Consent is stored as the *set*
  asked for rather than a yes/no flag, so a script later edited to want more
  no longer matches what was approved and waits again. A script that asks for
  nothing needs no approval at all — it can only `log`, and prompting for that
  would train people to click through the prompts that matter.

  Preferences ▸ Plugins lists what is installed, what each one wants in plain
  language, and turns them on and off individually, applied on Ok without a
  restart like the rest of the dialog. A plugin that fails to
  compile stays **enabled** and shows the reason — that it is broken is a fact
  about the script, not a setting to be undone on your behalf. Also
  `--plugins on|off` from the command line. Worked examples are placed in
  the plugins folder — **switched off**, unapproved, and not recreated if you
  delete them — so there is something to read before there is something
  running: one that only watches, an **RSS reader** that uses every
  subsystem there is, keeping your feeds in one list and the selected feed's
  torrents in another, under an RSS menu it adds to the menu bar, a media
  player launcher, **`diskguard.lua`**, the Lua one, which pauses
  downloads when their disk is nearly full and resumes what it paused once
  there is room, and **`search.lua`**, a search engine that asks the indexes
  ticked in its Configure window: seven public torrent sites - The Pirate
  Bay, LimeTorrents, Torrents.csv, the Internet Archive, YTS, Nyaa and
  AniRena (through its API when an API key is set under its gear) - and a
  Jackett or Prowlarr server; see `docs/PLUGINS.md`. When NanoTorrent
  carries a newer version of a shipped plugin than a profile has,
  Preferences offers it with an *Install* button.

  The reader's auto-downloader is a complete one: must contain and must not
  contain with `|` alternatives, an optional regular-expression mode, an
  **episode filter** (`1x25-` for episode 25 onward, `1x1-10` for a range,
  `2x` for a season), a **smart episode filter** that takes each episode once
  however often it is re-uploaded, "ignore later matches for N days", a label,
  a save path, add-paused, and a list of feeds the rule applies to. Its
  Settings hold the four that belong to the reader as a whole: how often to
  check, how many articles to keep per feed, whether the downloader runs at
  all, and whether a REPACK or PROPER may replace an episode already taken.

  All of it is a **form**, drawn by the host from a description the script
  gives it (`ui_form`) — so the rule editor is a dialog rather than a line of
  punctuation, and it looks the same in the desktop window and the web
  interface. That primitive is part of the plugin API, not something the RSS
  reader has to itself. Each example
  is offered once by name rather than only into a folder that does not exist
  yet, so an upgrade brings a newly added one to a profile that already has the
  folder. Scripts get the same reach over the session as an authenticated web
  client, so anyone who can write to the plugin folder can delete downloaded
  data: see [docs/PLUGINS.md](docs/PLUGINS.md).
- **Single-instance** — a second launch forwards its command line (torrent
  files / magnet links) to the running instance and exits, raising the existing
  window whether or not it had anything to forward. Launching with no arguments
  used to be a no-op, which from the outside is indistinguishable from the
  program failing to open.
- **Translations** — all 76 languages, **complete**: every string the UI can
  show is translated in every locale, compiled into the executable and picked
  from a scrollable list in Preferences, each shown by its native name
  ("Nederlands (Nederland)"). A fresh install always starts in English
  (the OS locale is deliberately not consulted) and English is the first entry.
  **Changing the language applies immediately** — no restart.
- **Stream to a player while it downloads** — the web interface serves byte
  ranges out of a file that has not finished, at
  `GET /api/torrents/{hash}/files/{index}/stream`. The Files tab of a torrent's
  panel grows a **Play** button (the browser's own player) and **Copy stream
  URL** for the ones worth streaming, so a container a browser cannot decode
  goes to VLC or mpv instead:

  ```
  vlc  "http://127.0.0.1:8443/api/torrents/<hash>/files/0/stream"
  mpv  "http://127.0.0.1:8443/api/torrents/<hash>/files/0/stream"
  ```

  NanoTorrent launches nothing — the URL goes to whatever plays it. Seeking
  works on an incomplete file: the reader blocks on the piece under the read
  head and the engine goes and fetches it, so dragging the scrubber pulls the
  pieces it needs rather than waiting for the ones before them. The web
  interface has to be switched on, and its password applies — VLC prompts for
  it, while mpv wants it inline:
  `mpv "http://user:pass@127.0.0.1:8443/api/..."`.

  On the default `tls_mode=self-signed` the two players differ, tested rather
  than assumed. **mpv plays it as-is** — ffmpeg, which mpv uses for HTTPS, does
  not verify by default (`--tls-verify=yes` makes it refuse). **VLC refuses
  until the certificate is accepted once**, which its dialog offers and
  remembers. The generated certificate names `localhost`, `127.0.0.1` and `::1`,
  so accepting it sticks for a loopback URL; a *LAN* address cannot be predicted
  when the certificate is written, so reach it by hostname from another machine.
  For a player on this machine, `tls_mode=off` bound to loopback is simpler than
  any of that and gives up nothing — TLS here exists to keep Basic credentials
  off the wire, and on 127.0.0.1 there is no wire.

- **Right-click a file, play it in VLC or mpv** — the shipped
  [`player.rhai`](docs/plugins/player.rhai) puts a *Play* item on the context
  menu of a file in a torrent's details panel, and on the same file's row in
  the web interface. It asks NanoTorrent for a URL for that one file and hands
  it to the player you picked in its settings: system default, VLC, mpv, or a
  program and arguments of your own. Playback starts while the torrent is still
  downloading.

  It is a plugin rather than a feature, and everything it uses is in the plugin
  API: `ui_file_menu` for the item, `on_file_menu` for the click, `stream_url`
  for the URL, `run` for the player. It arrives **switched off**, asks for
  `execute` in plain language, and does nothing at all until you approve that —
  the same as any script you write yourself.

  The URL it hands over carries a **capability token**, not your password: good
  for that one file, dead half an hour after its last use, never written to
  disk. A plugin cannot read the web interface's password, and a token cannot
  reach anything but the bytes it was minted for.

- **An API a third party can build on** — the web interface's routes are the
  integration surface, and the gaps against what the desktop can do are closed:
  `GET /api/torrents/{hash}/peers` for the swarm (each peer's client,
  connection, progress, bytes each way and, with GeoIP on, country) and
  `GET /api/torrents/{hash}/magnet` to export a torrent already added. Plugins
  reach the same capabilities through Rhai or Lua, under the permissions in
  [docs/PLUGINS.md](docs/PLUGINS.md) — the rule being that anything the web
  interface can do with its password, a plugin can do with a granted permission.

- **qBittorrent-compatible API** (optional, off by default) — a second API,
  under `/api/v2`, shaped like qBittorrent 5.0's Web API (version 2.11.2), so
  tools written for qBittorrent can drive NanoTorrent without knowing it is
  not one: Sonarr, Radarr, Lidarr, Readarr, Prowlarr, autobrr, and qBittorrent
  phone remotes. NanoTorrent's own `/api` routes are not changed by it — the
  two sit side by side, and the browser interface keeps using its own.

  **Switching it on.** It rides on the web interface, so that has to be on
  first, with a password. Then any one of:

  - Preferences ▸ Web interface ▸ *qBittorrent-compatible API*, then OK;
  - `nanotorrent --set web-qbittorrent-api true`, which takes effect the next
    time the web interface starts;
  - the settings drawer in the browser interface (also from the next start,
    like every `web-*` setting changed there).

  **Connecting Sonarr or Radarr.** Add a download client of type
  *qBittorrent* and give it the web interface's address, port, username and
  password. Tick *Use SSL* unless TLS is off (`web-tls-mode off` is only
  allowed on 127.0.0.1). With the default self-signed certificate, set
  Sonarr's *Settings ▸ General ▸ Certificate Validation* to *Disabled for
  Local Addresses* (or give NanoTorrent a real certificate with
  `web-tls-mode custom`). The *Category* you give it becomes a NanoTorrent
  label; it is created on first use.

  **Logging in** works as in qBittorrent: `POST /api/v2/auth/login` with a
  form of `username` and `password` answers `Ok.` and sets an `SID` cookie,
  or answers `Fails.`; a request without a session gets `403`, which these
  clients read as "log in again". It is the web interface's own account and
  password, under the same brute-force lockout (a locked-out address gets
  qBittorrent's `403` *banned* reply). Basic auth is accepted too. Sessions
  last an hour from their last use and do not survive the web interface
  restarting. The cookie opens `/api/v2` only, never NanoTorrent's own
  `/api`.

  ```sh
  curl -c jar -d 'username=nanotorrent&password=...' http://127.0.0.1:8443/api/v2/auth/login
  curl -b jar http://127.0.0.1:8443/api/v2/torrents/info?filter=downloading
  ```

  **What answers:**

  | Scope | Actions |
  | --- | --- |
  | `auth` | `login`, `logout` |
  | `app` | `version`, `webapiVersion`, `buildInfo`, `preferences`, `setPreferences`, `defaultSavePath` |
  | `transfer` | `info`, `speedLimitsMode`, `toggleSpeedLimitsMode`, `setSpeedLimitsMode`, `downloadLimit`, `uploadLimit` |
  | `torrents` | `info` (with `filter`, `category`, `tag`, `sort`, `reverse`, `limit`, `offset`, `hashes`), `properties`, `files`, `trackers`, `add`, `delete`, `stop`/`start` (and the pre-5.0 `pause`/`resume`), `setForceStart`, `recheck`, `reannounce`, `setLocation`, `topPrio`, `bottomPrio`, `increasePrio`, `decreasePrio`, `setShareLimits`, `filePrio`, `categories`, `createCategory`, `editCategory`, `removeCategories`, `setCategory`, `tags`, `createTags`, `deleteTags`, `addTags`, `removeTags`, `addTrackers`, `editTracker`, `removeTrackers` |
  | `sync` | `maindata` |

  Reads take GET or POST; anything that changes something takes POST only
  (`405` otherwise), which keeps it behind the same cross-site check as the
  rest of the interface. Anything else is `404`.

  **How NanoTorrent's terms map:**

  - **Categories are labels.** A category's save path is the label's save
    path, and adding with a category that does not exist creates it.
  - **Tags are tags** — the same ones Preferences and the browser show.
  - **States** use qBittorrent 5.0's names: `downloading`/`stalledDL`,
    `uploading`/`stalledUP`, `stoppedDL`/`stoppedUP`, `queuedDL`/`queuedUP`
    (waiting for a queue slot), `checkingDL`/`checkingUP`, `metaDL`, `error`.
    The `forced*` states are never reported.
  - **Paths:** `save_path` is the folder a torrent is in and `content_path`
    is the torrent's own folder (or its one file), as qBittorrent reports
    them. File names in `torrents/files` are relative to `save_path`.
  - **File priorities:** qBittorrent's 0 / 1 / 6 / 7 are NanoTorrent's
    skip / normal / high / maximum.
  - **Share limits:** `-2` follows the global limit and `-1` means none, both
    ways.
  - **`setLocation` moves the data**, as in qBittorrent.
  - **`sync/torrentPeers`** lists each peer's address, client, connection
    (`BT` or `μTP`, with qBittorrent's `P` flag for the latter), progress,
    bytes each way and - with GeoIP switched on, which `show_flags` reports -
    its country. Always a full update. Speeds are not tracked per peer and
    come back as `0`.

  **What it does not do:**

  - **No fetching URLs.** `torrents/add` takes magnet links from `urls` and
    `.torrent` files as uploads; an `http(s)` URL is logged and skipped. The
    server fetching any address it is handed is a way to make it reach hosts
    only it can see. Sonarr and Radarr upload the file themselves, so this
    does not affect them.
  - **No changing preferences.** `app/preferences` reports the settings that
    have a counterpart; `app/setPreferences` answers `200` and changes
    nothing. Settings are changed in Preferences, the browser's drawer or
    with `--set`, which validate them.
  - **`sync/maindata` is always a full update.** Every client has to handle
    one, since it is what the first request gets.
  - **Renaming** is `torrents/rename` (the name shown) and
    `torrents/renameFolder` for the torrent's own top folder only.
    `torrents/renameFile` is not offered: a file's name inside the torrent is
    the metadata's, which the engine finds the data by.
  - **Not offered:** per-torrent speed limits, renaming files,
    sequential download, super-seeding, RSS, search and the log. A field qBittorrent has and NanoTorrent does
    not is still sent, with the value qBittorrent itself uses for "unknown" or
    "off" (`-1`, `0`, `""`), so a client reading it does not trip on a
    missing key.
  - `app/version` says `v5.0.2`, because some clients check it.
    `app/buildInfo` says what is really answering.

- **Update check** — asks GitHub for this repo's latest release
  (`/releases/latest`, so never a draft or prerelease) and opens a window when
  its tag beats the running version, offering the release page or **Ignore this
  update**, which silences that one version without switching the check off.
  It runs at startup unless Preferences ▸ General ▸ *Check for updates on
  startup* is cleared, and on demand from **Help ▸ Check for update** — which
  runs whatever that preference says, since asking is explicit, and is the only
  path that also reports "no update available" or a failure to reach GitHub.
  The startup check stays silent unless there is something to say. Where
  **Download** goes depends on which install is running: a Microsoft Store copy
  is sent to its own Store page, because the installer cannot upgrade a
  packaged app - it would only put a second NanoTorrent beside it. Endpoint and
  toggles live in `update_checks.*` (`--set check-updates`, `--set update-url`),
  so it can be pointed at a fork.
- **Crash log** — a panic hook writes a backtrace to the logs folder (the
  original used Crashpad; there is no upload). A failure during startup, before
  the window exists, is reported rather than lost to the GUI subsystem's absent
  stderr. It always goes to stderr; on Windows, where a GUI-subsystem build has
  no stderr to go to, it also raises a message box - unless it was started
  through `nanotorrent` from a terminal, since the shim sets a variable saying
  a console is attached and a modal dialog is the wrong answer to a command
  someone typed (in a script it blocks until somebody clicks it). That includes
  a second copy failing to hand its arguments to the first, which used to exit
  silently and look exactly like not starting.

## Protocol support (BEPs)

What the engine actually does, not what the settings database has a key for.
Verified against the vendored librqbit 9.1.0 sources rather than assumed.

| BEP | Title | Status | Notes |
| --- | --- | --- | --- |
| [3](https://www.bittorrent.org/beps/bep_0003.html) | The BitTorrent protocol | **Full** | |
| [5](https://www.bittorrent.org/beps/bep_0005.html) | DHT | **Full** | Routing table persisted to `dht.json`. Skipped for private torrents. |
| [6](https://www.bittorrent.org/beps/bep_0006.html) | Fast extension | **Full** | All five messages, advertised and implemented. `have all` / `have none` replace a whole bitfield; `reject request` puts a piece straight back in the queue instead of waiting out a timeout, and is now sent rather than dropping the connection when we decline a request. |
| [9](https://www.bittorrent.org/beps/bep_0009.html) | Metadata exchange | **Full** | `ut_metadata` — what makes magnet links work. |
| [10](https://www.bittorrent.org/beps/bep_0010.html) | Extension protocol | **Full** | Carries the `NanoTorrent <version>` client string. |
| [11](https://www.bittorrent.org/beps/bep_0011.html) | Peer exchange | **Full** | `ut_pex`, toggleable in Preferences. Passes on the peers that connected to it as well as those it dialled, with the per-peer flags libtorrent requires (patch 0037); checked against qBittorrent and libtorrent in the swarm lab. |
| [12](https://www.bittorrent.org/beps/bep_0012.html) | Multitracker metadata | **Full** | Tiers are announced to and shown per-tier in the Trackers tab. |
| [14](https://www.bittorrent.org/beps/bep_0014.html) | Local service discovery | **Full** | Preferences ▸ Connection, on by default. Finds peers on the same network without a tracker or the DHT. |
| [15](https://www.bittorrent.org/beps/bep_0015.html) | UDP tracker protocol | **Full** | |
| [17](https://www.bittorrent.org/beps/bep_0017.html) | HTTP seeding (Hoffman style) | **Yes** | `httpseeds` is read, and each URL becomes a synthetic peer like BEP 19's. Piece-oriented rather than file-oriented: one request names the info hash and a piece index, and the body is that piece. Rare in the wild, and free once the peer-shaped shell for BEP 19 exists. |
| [19](https://www.bittorrent.org/beps/bep_0019.html) | WebSeed (HTTP/FTP seeding) | **Partial** | `url-list` (GetRight style) is read and each seed becomes a synthetic peer served by HTTP range requests, so pieces are hash-verified like any other. One request per *piece*, not per 16 KiB chunk, and a failed fetch retries rather than killing the seed — both learned from a live test. FTP is not spoken: it is in no BEP and no client speaks it. |
| [20](https://www.bittorrent.org/beps/bep_0020.html) | Peer ID conventions | **Full** | Azureus-style `-NT-`, or fully random in anonymous mode. |
| [21](https://www.bittorrent.org/beps/bep_0021.html) | Extension for partial seeds | **Full** | `upload_only` is set when we connect with everything already downloaded, and two upload-only ends disconnect instead of holding a connection with nothing to trade. |
| [23](https://www.bittorrent.org/beps/bep_0023.html) | Compact peer lists | **Full** | |
| [27](https://www.bittorrent.org/beps/bep_0027.html) | Private torrents | **Full** | Honoured on add (no DHT), and settable when creating one. |
| [29](https://www.bittorrent.org/beps/bep_0029.html) | uTP | **Full** | Preferences ▸ Connection, **off** by default — it adds a UDP socket on the same port, and upstream still calls it experimental. Worth enabling where TCP is throttled. |
| [47](https://www.bittorrent.org/beps/bep_0047.html) | Padding files | **Full** | Recognised, skipped, and hidden from the file lists (Preferences ▸ General to show them). Generated for hybrid torrents, which need them so their v1 and v2 layouts agree. |
| [52](https://www.bittorrent.org/beps/bep_0052.html) | BitTorrent v2 | **Full** | Downloading is complete: **v2-only `.torrent` files and v2-only magnets both download and seed**, verified against their merkle piece hashes — implemented in `src/bittorrent/v2.rs` on top of engine seams, since no librqbit release implements BEP 52 ([rqbit#546](https://github.com/ikatson/rqbit/issues/546)). A v2-only magnet joins under its truncated SHA-256 hash, fetches the info dict over BEP 9, then fetches `piece layers` with the hash messages (21/22/23) and checks each against the file's `pieces root` before any data is requested. **Hybrids announce under both info hashes** from their first start (patch 0033) and accept incoming connections on either, so they are present in both swarms; their data transfer uses the v1 half, as every client does. A v2-only torrent announces to its own trackers, and *Copy magnet* gives it a `btmh:` link. Seeding answers every hash request - piece layers and above from the tree, the 16 KiB block hashes below them worked out from the piece on disk (patch 0034). A hybrid without `piece layers` (every hybrid magnet) fetches them from v2 peers, and once a hybrid has them each piece is checked against **both** halves; a hybrid whose halves disagree is refused or paused with the reason. Creating v1, v2 and hybrid torrents works. Checked against libtorrent 2.0.11 both ways over loopback - a hybrid magnet fetches its layers from libtorrent and serves them to a second libtorrent, which verifies its v2 trees - and block-hash requests between NanoTorrents and a bare v2 test peer; and in the swarm lab with qBittorrent 5 and Transmission 4 too, over delayed, lossy links and through NAT, where libtorrent fetched block hashes from NanoTorrent to single out a corrupt peer. Not yet on the public internet. See below. |

Not a BEP, but worth listing beside them: **MSE/PE** connection encryption (the
Vuze/Azureus specification) is implemented in `src/bittorrent/mse.rs` and wired
into the engine through a vendored transform seam, in both directions, with
require-encryption toggles for each.

## Known differences / not yet ported

- **Piece selection is sequential-ish by design.** librqbit asks for pieces in
  file-priority order, taking the first and last piece of each file before the
  rest (`file_info.rs::iter_piece_priorities`).

  That means the two boxes people go looking for — "download in sequential
  order" and "download first and last pieces first" — describe what
  NanoTorrent already does, always, and a toggle for either would be a checkbox
  that changes nothing.

  Rarest-first now runs on top of that ordering (patch 0019): the rarest piece
  a peer can actually serve wins, compared only within a file's priority rank,
  with iteration order as the tiebreak. So priorities still decide which file
  gets attention, and the first/last-piece behaviour survives wherever rarity
  does not discriminate — which is most of the time in a healthy swarm.
- **v2 seeding.** A torrent added from a `.torrent` serves its piece layers,
  so someone else can bootstrap a v2 magnet from us, and the v2 handshake bit
  goes on for exactly those torrents. A v2-only magnet serves the layers it
  fetched as soon as they verify, and keeps them in its stored `.torrent`.
  All of it survives a restart, applying Preferences, recheck, move and
  tracker edits: every `.torrent` add, persistence's own included, goes
  through `v2::apply` (engine patch 0031). Before that, a v2-only torrent came
  back from any of those as a different torrent that could not verify a piece.

  The rest of BEP 52 came with patch 0034. A request for 16 KiB block hashes
  - what a libtorrent peer sends when a piece fails, to find the bad block -
  is answered from the piece on disk, read on the blocking pool one request
  per peer at a time, and only once those bytes hash to the piece hash. A
  hybrid that arrived without `piece layers` (every hybrid magnet) asks live
  v2 peers for them, a few at a time, believes them only once they prove to
  each file's `pieces root`, and from then on serves them and checks every
  piece against both halves. A hybrid whose halves list different files is
  refused at the add; one whose halves hash different data - every piece
  passes one and fails the other - is paused with the reason, as libtorrent
  does, rather than re-downloading forever. Once fetched, the pieces it already
  had - checked against v1 alone until then - are read back and checked
  against v2, and only then are the layers kept in its stored `.torrent`, so
  a restart, recheck or move does not fetch them again.

  Which connections may carry the hash messages follows BEP 52 as libtorrent
  reads it (patch 0035): one under the v2 hash, or under a hybrid's v1 hash
  with the upgrade bit, which we answer under the v2 hash. libtorrent drops a
  peer that sends hash messages on any other connection - which NanoTorrent
  did, until the libtorrent test below found it - and peers that found us in
  a hybrid's v2 swarm were turned away at the handshake.

  `vendor/librqbit/PATCHES.md` (0008, 0009, 0019, 0031, 0033-0036, 0038) has
  the detail. `a_v2_peer_gets_block_hashes_from_our_disk`,
  `a_hybrid_magnet_fetches_its_layers_from_a_v2_peer` (with a restart and a
  recheck after the seeder is gone), `pieces_had_before_the_layers_came_are_checked_against_them`,
  `a_hybrid_whose_halves_disagree_is_paused_with_the_reason` and
  `a_hybrid_connection_is_v2_by_both_ends_reckoning` run each over a real
  connection. `a_hybrid_magnet_trades_layers_with_libtorrent` (ignored by
  default; `tools/libtorrent-hybrid-peer.py` runs the other end) has
  libtorrent 2.0.11 make and seed a hybrid with its own pad files, NanoTorrent
  fetch it by magnet - both hashes, and v1 alone - with its layers, first as
  if behind NAT (the tracker never hands out its address, so every connection
  is one NanoTorrent opened) and then reachable, and a
  second libtorrent download it from NanoTorrent alone, asking it for the
  layers, and finish with its v2 trees complete and verified.

  Seeding has been checked against libtorrent 2.0.11, over loopback: it
  downloads a v2-only torrent of four files from NanoTorrent and verifies every
  one (`seeds_v2_for_an_outside_client` in `src/bittorrent/v2.rs`, ignored by
  default — it waits for an outside client). That found libtorrent asking for a
  whole 16 KiB block past the end of the data, which patch 0028 now answers.
  The wire format matches libtorrent's byte for byte, the merkle arithmetic is
  checked both directions, and the serving path is checked by feeding its
  answers back through the same verification a receiving client applies.

  It has since crossed an emulated network. The swarm lab
  (`tools/swarm-lab/lab.sh`, see `docs/BUILDING.md`) puts two NanoTorrents -
  one behind a NAT router - in a swarm with qBittorrent 5, Transmission 4
  and two libtorrent 2.0.11 peers, every link given delay, jitter, loss and
  a rate cap. A hybrid magnet, v2-only and v1 torrents all complete with
  identical bytes everywhere, piece layers fetched and kept; libtorrent asks
  NanoTorrent for block hashes to find which peer sent a corrupt piece and
  bans that one only; required encryption, uTP, PEX both ways and a
  trackerless DHT swarm each work, the first two switched on while running.
  It found patches 0036 and 0037.

  On the public internet (2026-12-27), behind a home NAT with no port
  forwarded: Debian 13.8's netinst, its web seeds removed so peers were the
  only source, came in whole from the swarm, and again from a bare magnet
  with no tracker - metadata and peers from the public DHT alone - matching
  Debian's published SHA-256 both times. The peers were qBittorrent,
  Deluge, rTorrent and Transmission, over TCP and uTP. That swarm is v1: no
  public v2 or hybrid swarm could be found to join, so v2 on the open
  internet is still to come.

  On macOS 26 (Tahoe, x86_64, in a VM, 2026-12-27 and 28): it builds with no
  clippy warnings, the test suite passes there (bar the three Windows-only
  drive-path tests), and the release build, wrapped in a `.app` the way the
  release workflow wraps it, starts on screen: the main window, the
  first-run "Encrypt the settings database?" dialog and the Local Network
  permission prompt, with the DHT connected.

  One quirk worth knowing: librqbit reads only a magnet's `xt` key, so a hybrid
  link that puts its v1 hash in `xt.1` looks v2-only to it. `v2::normalise_magnet`
  promotes the v1 hash into `xt` first, and also accepts the base32 form.

  The libtorrent v2 test swarm this was verified against has since gone dark:
  the DHT still hands out peer records for the hash, but none of them accept a
  connection, on any platform. The ignored test
  `a_real_v2_magnet_resolves_against_the_live_swarm` therefore fails for want of
  a seed rather than for want of code; `who_has_this_infohash` tells those two
  apart before you go looking for a bug.

## Platform notes

Not shortcomings, and nothing here is waiting on work — this is what the three
operating systems do, and an app that behaved otherwise would be the surprising
one. Collected so nobody has to file them twice.

- On **macOS**, local service discovery and UPnP trip Local Network Privacy:
  the system asks for permission on first launch, because both send multicast
  on the local network (LSD to find peers, UPnP to find the router) and both
  are on by default. The bundle carries an `NSLocalNetworkUsageDescription` so
  the dialog says why. Declining disables LSD and UPnP (NAT-PMP and PCP with
  it, since they talk to the router too; the log then shows "No route to
  host" for the UPnP search once a minute) - so behind a router
  the port has to be forwarded by hand - and nothing else.
- **Desktop notifications need the platform to provide one.** Windows and macOS
  always can; on Linux they go to the D-Bus notification daemon, so a session
  without one (a headless box, a bare WM) logs a warning and shows nothing.
  There is no way for a client to supply the daemon it is talking to. On macOS
  the notification is attributed to the `.app` bundle, so a binary run straight
  out of `target/release` may show under a different name.
- **Windows will not let an app force-set the `magnet` protocol default** when
  another client registered it system-wide. That is anti-hijacking, and it
  applies to every application equally; the associations button registers
  NanoTorrent and opens Settings ▸ Default apps so you can confirm it.
- On **Wayland** each window sends its own icon through
  `xdg-toplevel-icon-v1` (KWin 6.1 and later, and other compositors with the
  protocol), so the icon is right without a matching `.desktop` entry - for a
  binary run straight from `target/release`, or an AppImage integrated under a
  different file name. winit 0.30 does not implement the protocol - its
  Wayland `set_window_icon` is an empty function - but hands out the raw
  `xdg_toplevel`, and `src/ui_slint/wayland_icon.rs` sends it from there on a
  queue of its own. A compositor without the protocol falls back to the
  `.desktop` entry named after the app id, `org.nanotorrent.NanoTorrent`,
  which `packaging/linux/install-desktop-entry.sh` and the packages install.

## History

**v0.5.2** answers three issues - a missing runtime on Windows, Pause all and
a sortable Peers tab - and closes two security gaps.

- **Windows: "msvcp140.dll was not found"** (#54) on a Windows without the
  Visual C++ runtime. Skia is C++, so `nanotorrent-gui.exe` imports
  `MSVCP140.dll` and `VCRUNTIME140.dll`, which a clean Windows 10 lacks;
  linking the runtime in statically would mean building Skia from source,
  as rust-skia publishes no static-CRT binaries. So the installer and the
  MSIX carry `msvcp140.dll`, `vcruntime140.dll` and `vcruntime140_1.dll`
  beside the exe - Microsoft's app-local deployment - copied from the Visual
  Studio redist folder by `installer/vcruntime.ps1`; the uninstaller removes
  them.
- **The installer writes the 64-bit registry.** NanoTorrent is built for
  64-bit Windows only, but the NSIS setup program is 32-bit, so its keys -
  the uninstall entry, the install folder and the Default-apps capabilities -
  landed in `WOW6432Node`, where Settings > Default apps does not look. It now
  uses `SetRegView 64`, moves an older install's keys over (keeping its
  folder), and refuses to run on a 32-bit Windows.
- **Pause all and Resume all** (#55) in the File menu and the tray icon's
  menu (`Session::set_all_paused`). Pausing takes queued torrents out of the
  queue, as pausing one by hand does; resuming leaves them queued, so the
  active-torrent limits hold. **Migrate from** gained *Add the torrents
  paused* (`ImportOptions.paused`): a torrent added paused is not checked
  until it is resumed, so a migrated list no longer hashes every file at
  once.
- **The Peers tab sorts** (#56) on a header click, by value rather than by
  the text shown (`sort_peers`): bytes as numbers, addresses as addresses,
  ties in address order. `ColumnHeader` gained a `sort` callback for it.
- **Double-click a sortable header** for the default order: the torrent
  list, the Peers tab, the Search window (the order results arrived in) and
  the web interface's table.
- **Security: Basic auth could outrun its lockout.** The form login checked
  the lockout and recorded a failure as one step; the web interface's Basic
  auth checked, then verified on the blocking pool, then recorded - so many
  guesses sent at once all passed the check, each holding Argon2's ~19 MiB.
  It now goes through the same serialised `login`, and
  `parallel_basic_auth_guesses_cannot_outrun_the_lockout` shows twenty
  parallel guesses get five tries.
- **Security: the single-instance hand-off no longer trusts port 37549.**
  The ordinary profile claimed itself by that fixed port, shared by every
  account on the machine, so whatever bound it first was handed the next
  launch's arguments and the profile's token - and could keep NanoTorrent
  from starting. Every profile now takes an OS lock on `instance.lock` in
  its own folder and listens on any free port written to `instance.port`,
  as portable profiles already did. A copy that finds 37549 held - an older
  NanoTorrent, or anything else - says so and stops, and sends it nothing.
- Check for updates opens only a `https://github.com/` page, else the
  releases page. maxminddb 0.35 and tauri-winrt-notification 0.9, plus
  `cargo update`. Smaller code trims from an over-engineering audit.

**v0.5.1** fixes the torrent list's scrollbar and magnet links on KDE, adds a
DHT router, and makes the shipped search engine ask seven public sites.

- **One search plugin, several indexes.** `torznab.lua` became
  `search.lua`, whose Configure window ticks the indexes it offers - each an
  engine of its own in the Search window, through a new `search_engines`: The Pirate
  Bay (apibay's JSON API), LimeTorrents (its search pages), Torrents.csv, the
  Internet Archive (items with a torrent; their web seeds mean no seed
  counts), YTS (each quality of a film a result, at the API address YTS now
  names), Nyaa (its search feed), AniRena (its search pages, or its API with
  a key) and Torznab, as
  before. The plugin itself is switched off until turned on, as qBittorrent's
  engines are; once on, every site is ticked and Torznab waits for a server
  address. Its `update:` line points at its copy on GitHub, so a site that
  changes is one fixed script away. EZTV, TorLock and 1337x sit behind
  Cloudflare's browser check, TorrentProject's domain is for sale and Solid
  Torrents' server is down, so those are not among them; Jackett or Prowlarr
  through the Torznab index still reach most of them. A profile that already
  has `torznab.lua` keeps it, and Preferences warns on its row while it is on
  beside `search.lua`. Tested against saved copies of each site's
  answers (`search_sites_tests.rs`), plus `live_site_searches`, an ignored
  test that searches the real sites.
- **AniRena through its API** when an API key (from the API Key section of
  an AniRena profile) is set under its gear: the key is exchanged for a
  bearer token, reused until it runs out and renewed once on a `401`, and
  searches return magnet links and the best seed counts any tracker saw. A
  refused key, or none, reads its search pages as before.
- **Newer shipped plugins are offered.** A plugin NanoTorrent ships is never
  overwritten in a profile, which may have changed it; when the build
  carries a newer `version:`, its Preferences row (desktop and web) says so
  with an *Install* button.
- **A gear after a checkbox in a plugin form** (`configure = true`), for
  settings of that one item: `on_ui_form_configure(form_id, field_id,
  values)`. The search plugin puts AniRena's API key and Torznab's server
  behind one. A plugin
  whose only surface is its settings no longer needs a window of its own -
  its form shows in one that closes with it, and closing that window
  cancels the form - so its *Open* button in Preferences stays greyed out.
- **`http_request`** for plugins: `http_get` with a method, headers and a
  body, for an API that wants its token in a header, a login that is a POST,
  or a site that refuses a client with no User-Agent. The same address check,
  30-second deadline, 4 MB ceiling and proxy as `http_get`, under `network`;
  the answer's headers come back too.

- The torrent list's vertical scrollbar only showed once the list was
  scrolled all the way right. The `ListView` was as wide as the columns,
  inside the `ScrollView` that scrolls sideways, so its bar sat at the far
  end of them. It is now pinned to the visible part (`x: -scroll.content-x`,
  `width: scroll.visible-width`) and scrolls sideways with the header
  (`content-x <=> scroll.content-x`), so the bar stays at the window's edge.
  The screenshot test shows it as `main-narrow` and `main-narrow-scrolled`.
- The Add window could open behind the main window. Started with a torrent,
  NanoTorrent built the Add dialog before showing the main window, which then
  came up over it; the arguments are now handled once the main window exists
  (`modal::once_created`). And on Wayland a window only comes to the front
  with the activation token the launcher - browser or file manager - hands
  out, which went to the second copy that forwards the link and exits, and
  which Slint never passes to a window anyway. The hand-off now carries
  `XDG_ACTIVATION_TOKEN` (or X11's `DESKTOP_STARTUP_ID`) to the running copy,
  and the Add dialog is created with it through winit's
  `with_activation_token`, in the window-attributes hook Linux now installs
  as well (`modal::activate_next`). Only a hand-off with the profile's token
  is believed, as before.
- Linux: a magnet link opened from a browser on KDE failed with "Unable to
  create KIO worker. Unknown protocol 'magnet'". The desktop entry said
  `Exec=nanotorrent %f` - a local file - so KDE tried to fetch the link
  through KIO first. It now says `%U`, and a `file://` URL that a desktop
  passes for a `.torrent` is turned into its path before anything reads the
  arguments (`file_url_to_path` in `main.rs`), for the window, the hand-off
  to a running copy and `--headless` alike. An AppImage integration tool
  rewrites its copy of the entry when it installs the new AppImage.
- The DHT also joins through `dht.gbitt.info:6881`, after librqbit's own
  `dht.transmissionbt.com:6881` and `dht.libtorrent.org:25401`
  (`EXTRA_DHT_BOOTSTRAP` in `session.rs`). `NANOTORRENT_DHT_BOOTSTRAP` still
  replaces the whole list.
- zbus 5.19.2 and 6.11.1 and zvariant 5.15.2, for RUSTSEC-2026-0740 and
  RUSTSEC-2026-0741: one malformed D-Bus message could cut the program off
  from the bus or use up its memory. Linux only - the tray (ksni),
  notifications (notify-rust) and accessibility (AccessKit) talk D-Bus.

**v0.5.0** adds Lua plugins beside Rhai, widens what a plugin can do, and adds
a benchmark.

- **Lua plugins.** A `.lua` file in the plugins folder is a plugin, with the
  same handlers, functions, permissions and approval as a `.rhai` one. The
  host API is now written once (`plugins/api.rs`, in JSON values) and handed
  to each language by an adapter (`rhai_host.rs`, `lua_host.rs`), so the two
  cannot drift apart. Lua 5.4 is vendored through mlua and sandboxed: only
  `table`, `string`, `utf8`, `math` and `coroutine`; no loaders, no
  `string.dump`, text chunks only; 64 MB per plugin; 10 million instructions
  per call, with `pcall`, `xpcall` and `coroutine.resume` rethrowing the
  stop so a script cannot catch its way past it. The header is
  `-- permissions: ...`. A `.lua` and a `.rhai` with one name are one
  plugin: the first loads and Preferences shows why the other does not.
  `diskguard.lua` ships as the Lua example, translated into all 76 languages.
- **More of the client reachable from a plugin.** `labels()`,
  `free_space(hash)`, `piece_map(hash, columns)` and `speed_limits()` under
  `read`; `rename` under `control`; `rename_folder` under `storage`;
  `create_label` and `delete_label` under `labels`; `resolve_magnet` under
  `network`; and `tick_every(seconds)`, so each plugin sets its own timer
  (5 s to a day). A new `speed` permission writes the transfer limits and the
  turtle switch (`set_speed_limits`, `set_alt_speed_limits`, `set_alt_speed`)
  and nothing else in the settings. Two new events:
  `on_torrent_duplicate` for a re-add, and `on_torrent_state(hash, name, old,
  new)`, polled every five seconds only while a plugin defines it. A host
  function given the wrong kind of argument now says which function and which
  argument, in both languages. A test fails if a host function is missing
  from docs/PLUGINS.md - which it found three already were.
- **`--benchmark [--quick] [FOLDER]`** measures piece hashing (the engine's
  own SHA-1 backend, one core and all; SHA-256 for v2) and disk write and
  read in the download folder, and says which of the two limits the download
  rate this machine can keep up with. Disk reads on Linux drop the test
  file's cache first, so the number is the disk's; elsewhere the output says
  the read may have come from memory. `cargo test --release full_benchmark --
  --ignored --nocapture` runs the full benchmark as a test, and
  `tests/benchmark.rs` runs the command itself from a portable copy of the
  binary with a profile of its own.
- **Every plugin function, tested from both languages.** A Rhai plugin and a
  Lua plugin call each host function against a real session and check what
  comes back; a function added to the API fails the test until it is called
  there. It found an old bug: a plugin regular expression with `\w` in it
  never matched, because one Unicode `\w` compiles to about 49 KiB and the
  limit was 64 KiB; it is now 512 KiB. It also caught Rhai's built-in
  `parse_json` winning over the shared one once every parameter became
  `Dynamic`, which `rhai_host` now registers with its exact type.
- **What qBittorrent plugins can do, in Rhai and Lua.** Not its Python format
  - the same reach. Items on the torrent list's right-click menu
  (`ui_torrent_menu`, `on_torrent_menu(id, hashes)`), a status-bar line
  (`ui_status_bar`), a section on a new *Plugins* tab in the details panel
  (`ui_details_tab`, `ui_details`, `on_details`), and a torrent-list column
  (`ui_column`, `ui_column_values`), each in the web interface too.
  `on_torrent_adding(info)` is asked about every add, from anywhere, before
  the engine sees it, and can refuse it or change its folder, label or paused
  state; `Session::add_torrent` waits up to ten seconds for the answer on a
  thread of its own, and not at all while no plugin defines the handler. A
  new `search` permission makes a plugin a search engine (`search_engine`,
  `search_results`, `on_search`, `on_search_download`) in a new Search window,
  desktop and web, with qBittorrent's categories and a sortable *Published*
  column; `torznab.lua` ships as the
  example, for Jackett and Prowlarr. Shared code lives in `plugins/lib/`
  (`import` in Rhai, `require` in Lua, bare names only) - which also closed
  Rhai's default module resolver, which would load a `.rhai` file from
  anywhere a script named. Plugins install from a file or URL in Preferences
  and the web interface, and update from the URL in their `-- update:`
  header when its `-- version:` is higher; an install never replaces a
  plugin that is there, so an approval cannot carry over to code nobody
  approved, and the web interface still cannot approve anything.
- **Places no torrent writes.** Whoever picks a save folder - the web
  interface, a plugin with `add` or `storage` - and whoever made the torrent
  could between them put a file anywhere this account can write, including
  where it would run: `plugins/lib`, `~/.config/autostart`, a shell profile,
  the Startup folder, a DLL beside a portable copy. Engine patch 0032 has
  `safe_join` ask a check NanoTorrent installs (`core::writeguard`) about
  every file a torrent opens, and the session asks it before its own moves
  and folder renames. Refused: NanoTorrent's plugins, session and language
  folders; files directly in the profile or beside the program; the home
  folder's hidden entries and `~/bin`; `~/Library`; `%APPDATA%`,
  `%LOCALAPPDATA%` and the PowerShell profile folders. On Windows a name is
  compared as Windows will create it - without a trailing dot or space, and
  without a `:stream` - so `plugins.` is `plugins`. The temporary and cache
  folders stay allowed unless one is set to the home folder or above it. Paths are compared as the
  system resolves them, symlinks and `..` included. A torrent already saved
  in one of those places reports an error on start and needs moving.
- **A label given at add time could go missing.** The one-second stats poll
  makes an entry for any torrent the engine has, and an add still being
  recorded is one: the engine answers before the task that records the add
  runs. That entry had no label, and the add's record deferred to it, so the
  label showed only after a restart and the Add dialog's file priorities
  were not applied. The poll's entry is now marked as a placeholder that the
  add replaces. Found by the plugin tests on a slower Windows machine.
- **A security pass over all of the above.**
  - A watchdog: a plugin whose handler runs for over a minute - a server that
    never answers, a Lua pattern backtracking in C - is switched off and the
    other plugins start again on a fresh thread, instead of all of them
    waiting behind it.
  - A plugin installed from the web interface waits for approval on the
    desktop, even one that asks for no permissions.
  - Lua's instruction budget cannot see inside one C call or a finalizer:
    `__gc` metatables are refused, and so are `string.rep` past the memory
    limit and `table.move` over ten million slots.
  - A Rhai value nested ten thousand deep, handed to `log`, overflowed the
    plugin thread's stack and aborted the client. Values handed to the host
    may nest 128 deep, and the thread reserves 256 MB of stack.
  - The web interface could fill in the settings form of an approved
    `execute` plugin, which is where `player.rhai`'s custom program comes
    from. A browser can no longer type into a plugin that starts programs,
    and no one can submit a form that is not open.
  - *Approve* grants the permissions the row showed, not whatever the file
    asks for by the time it is clicked.
  - Plugin downloads stay on https through redirects.
  - The web page's inlined translation table escapes `<`. A lang file beside
    the program could otherwise end the `<script>`; on Windows a torrent
    named `lang.` could write one there, until the write guard learned that
    Windows drops a trailing dot.
  - A move into a guarded folder is refused before any file moves, rather
    than halfway.
  - The benchmark's scratch file is created new, never through a link
    planted under its name.
- **The GPU renderer cannot lock you out.** A driver that crashes creating
  the GPU surface used to crash every start until the setting was changed
  from the command line. A start that dies before its window is up is now
  noticed by the next, which goes back to the CPU renderer (see *Rendering*
  above).
- **Hybrid and v2 torrents, engine side.** Engine patch 0033: a hybrid added
  running announced under its v1 hash only, so a v2-only client could not
  find it until a pause, a reannounce or a restart; it now joins both swarms
  from the first start. A v2-only torrent never announced at all - the bytes
  handed to the engine were the synthetic info dict without the file's
  announce list - and now keeps its trackers; Copy magnet gives it a BEP 52
  `btmh:1220...` link. Web seeds were started only by a fresh add, so a pause,
  a restart or a recheck lost them; they now come back with the torrent.
- **BitTorrent v2, the rest of it** (engine patch 0034). BEP 52 now reads
  **Full**: a v2 peer's request for a piece's 16 KiB block hashes is answered
  from the piece on our disk, after checking it still hashes right; a hybrid
  added without `piece layers` - every hybrid magnet - fetches them from v2
  peers over the hash exchange, then serves them; and every hybrid piece is
  checked against both its v1 and v2 hash once the layers are in. A hybrid
  whose halves list different files is refused; one whose halves describe
  different data is paused with an error naming it. The engine also runs the
  `.torrent` hook on a resolved magnet, so a hybrid magnet gets all of this
  - and its v2 swarm - in its first session, not after a restart. Fetched
  layers are kept, after the pieces had before they came are checked against
  them too. A torrent of files that each fit in one piece now advertises v2
  too: it has block hashes to give. Tested against libtorrent 2.0.11 both
  ways, which found that libtorrent dropped every connection it opened to us
  for a hash message on what it counts as a v1 connection, and that peers
  from a hybrid's v2 swarm were refused at the handshake (patch 0035).
- **A folder with one file in it lost its folder** (engine patch 0036). The
  engine gave a torrent its own directory only when it held two or more
  files, so `Album/track.flac` landed as `track.flac` - not where qBittorrent,
  Transmission or libtorrent put it - and NanoTorrent's own "create and seed"
  of such a folder looked for the file beside the folder and downloaded it
  again. The torrent's form decides now; a v2-only torrent with one file at
  its root is that file alone, as libtorrent reads it. "Create and seed"
  finds its source for v1, v2 and hybrid; torrents already added stay where
  they are. Found by a swarm lab run against qBittorrent, Transmission and
  libtorrent.
- **No libtorrent client took a peer from NanoTorrent's PEX** (engine patch
  0037). Its PEX messages left out the flags byte per peer, and libtorrent -
  so qBittorrent and Deluge - discards a peer list without one, whole. They
  also named only the peers NanoTorrent had dialled, never those that
  connected to it, which on a reachable client is most of them. Both fixed;
  found by the swarm lab.
- **An encrypted peer from a hybrid's v2 swarm was dropped** (engine patch
  0038) before its handshake: the encryption handshake looked for the
  torrent under its v1 hash only.
- **A file priority set the moment a torrent was added could be lost.**
  "Added" was announced as soon as the engine listed the torrent, a moment
  before its own record was written, so a priority set in that moment - by
  a plugin's on-added hook, or a qBittorrent-API client right after its
  add - was refused and dropped without a word. Seen as an intermittent
  test failure on Windows; "added" now waits for the record.
- **A torrent waiting for a queue slot said "Stopped".** The queue limits
  pause what does not fit, and start it again when there is room - but it
  showed as stopped, in the window, the web page and the qBittorrent API
  (`stoppedUP`). It is "Queued" now (`queuedDL`/`queuedUP`, `status =
  "queued"` in filters, `DownloadingQueued`/`UploadingQueued` to plugins). A
  queued torrent paused by hand is the user's again: it stays paused when a
  slot frees up, where before the queue started it anyway.
- **UPnP has a switch** (Preferences ▸ Connection, `--set upnp`, on by
  default as it always was). It asks the router to forward the listening
  port, which is what lets peers reach a client behind a home router. Strict
  mode still turns it off. The swarm lab tests it against a UPnP gateway on
  its NAT router: switched on, a peer outside that can only connect in
  downloads from the NanoTorrent behind it; switched off, the router is not
  asked again and the port closes when the lease runs out. It forwards UDP
  as well as TCP - the listening port for uTP, and the DHT's own port - where
  librqbit had leased TCP only, which left uTP and the DHT unreachable behind
  a router (patch 0039; the lab checks a uTP connection and a DHT ping from
  outside, and a download over uTP alone). The mappings are named
  `NanoTorrent` on the router's page, not `rust UPnP`. A router that
  describes itself as IGDv2 (`WANIPConnection:2`) got no forward at all,
  because librqbit took only version 1 from the description; it takes
  either now (patch 0040). Such a router's IPv6 firewall service
  (`WANIPv6FirewallControl`) is asked too, for a pinhole per port - over
  IPv6, from this machine's own address, which is what miniupnpd insists
  on, and over IPv4 if that fails - renewed with the lease and deleted when
  the switch goes off.
- **NAT-PMP and PCP**, for routers that offer those instead of UPnP (Apple's,
  and many firewalls): the same switch, the same ports, asked of the default
  gateway in PCP first and NAT-PMP if that is all it speaks; leased for two
  minutes, renewed every one, and deleted when the switch goes off. Over
  IPv6, where there is no NAT but the router's firewall still keeps new
  connections out, PCP asks the IPv6 gateway to open the same ports to this
  machine's own address. Changing a setting restarts the session, and the
  new session's mappings wait for the old one's deletes, so a change cannot
  leave the ports closed until the next renewal. The log says which gateway
  was asked and whether it answered. The lab runs scenario U against a
  router speaking UPnP (IGDv1 and IGDv2), NAT-PMP and PCP, over IPv4 and
  IPv6. On Windows a stand-in PCP gateway on the VM's network answered over
  both: the IPv4 gateway found with `GetBestRoute`, the IPv6 one - a
  link-local router, with its zone - with `GetBestRoute2`. On macOS 26 a
  stand-in on the VM's gateway mapped both ports and saw them deleted on
  stop.
- **The qBittorrent API lists peers** (`sync/torrentPeers`), so a front-end's
  Peers tab works, with each peer's progress and, with GeoIP on, its country.
  The web API's and plugins' peer rows gained four fields: `client`,
  `connection`, `uploaded_bytes` and `progress`, and the desktop Peers tab
  shows them as columns. The web page gained a Peers tab of its own. Both
  tabs are tested with a real peer: a second session downloading the
  selected torrent at 1 KiB/s, so it is connected and part of the way when
  the row is read.
- **A speed limit under 16 KB/s stopped transfers instead of slowing them**
  (engine patch 0041). The engine's limiter refused outright any request
  bigger than one second's worth - and every block is 16 KiB - so the peer
  was dropped, under a low download limit, a low upload limit, or low
  alternative limits. A block now waits for its bytes a second's worth at a
  time. Under about 2 KB/s a block still cannot be asked for within the
  engine's 10-second idle timeout, so that is the floor.
- **Hardened against hostile input, from a security audit.** A UPnP answer
  from any host on the LAN could crash the client with a deeply nested
  description; answers are now size- and time-capped, depth-checked, and only
  taken from the router that sent them (engine patch 0042). A peer that
  connected and said nothing held an encrypted-handshake slot for ever; it
  now gets 20 s. A v2 magnet's peer could hand over hash layers nobody asked
  for, and a v2 torrent could claim billions of pieces. The web login's lockout
  counts an IPv6 attacker per /64, and password checks no longer tie up the
  server. A PicoTorrent import cannot set the web interface's or plugins'
  settings; a uTorrent import does not open network-share paths (which leaks
  the Windows login hash); the portable-copy offer stages the database
  owner-only. Plugins: torrent events need `read`, logging is capped, Lua's
  table functions cannot be looped in C, a folder is renamed only if it holds
  nothing but the torrent's files, an `execute` plugin takes only ids it drew
  from the web interface, `http_get` cannot fetch a `stream_url`, and a Rhai
  plugin is held to 64 MB like a Lua one (closures had slipped past Rhai's
  own size checks). Handing a torrent to the running copy over the loopback
  port now takes the profile's owner-only `instance.token`: any account on
  the machine could reach that port, and a headless copy adds what it is
  handed at once.
- **A recheck could look like a remove and an add.** A recheck, a move, a
  tracker edit and a folder rename have the engine forget the torrent and add
  it straight back; a once-a-second scan that fell in between toasted
  "Added: <name>" and told every plugin the torrent had gone and come back.
  Those torrents are now marked for the length of the re-add.
- **The first Add magnet on GNOME came up empty.** Mutter tells a Wayland
  client what is on the clipboard only as keyboard focus arrives from another
  client, and the listener started just after. It now starts on the first
  event of the first window up; KWin had hidden this by telling late
  listeners too.
- **A portable copy's single-instance channel** is an `instance.lock` and an
  `instance.port` file in its folder, held with an OS file lock, instead of a
  port derived from the folder - another program listening there was taken
  for a running copy.
- **https errors say why** - a plugin install or the update check reports
  e.g. "invalid peer certificate: UnknownIssuer", not only "error sending
  request".
- **Tests.** Besides the plugin functions: the desktop window driven
  off-screen, the web and qBittorrent APIs endpoint by endpoint, and the web
  page in a real browser. Checked in VMs - Ubuntu 24.04 GNOME on Wayland,
  Xwayland and Xorg, the AppImage included, and Windows: notifications, file
  associations, start at login, https, the GPU fallback, and a magnet link
  copied in another program filling Add magnet. macOS gets the clipboard
  check in the visual workflow.

**v0.4.10** takes two more GitHub requests.

- `.torrent` files can be dropped on the window (#49). Slint has no drop
  event; winit's is reached through `on_winit_window_event`, and the files
  go to `handle_params`, as double-clicked ones do. Not on Wayland, which
  winit 0.30 does not support for drops. The web interface already took
  drops.
- More colours (#50): the progress bars, which were a fixed blue, and the
  selection, which followed the desktop's accent and could clash with them -
  orange on blue for the reporter. `--set color-progress` and
  `color-selection`, and two checkboxes that outline and/or shadow the text on
  a selected row (`RowText` in `globals.slint`: the shadow is a second copy of
  the text, one pixel down and right; the outline is `Text`'s stroke). With
  either on, a selected row keeps its state colours. Preferences shows two
  example rows that follow the settings before Ok. Migration
  `20261222000000` adds the four settings.
- The window icon on Wayland. KDE showed its generic "W" whenever no
  `.desktop` file was named exactly after the app id - as with an AppImage
  that an integration tool had installed as `org.nanotorrent.nanotorrent.desktop`.
  Each window now sends its icon itself (`xdg-toplevel-icon-v1`; see
  *Platform notes*). The three crates it needs were already in the tree under
  Slint.
- BitTorrent v2, from comparing with [spill](https://github.com/spillrs/spill),
  a new Rust engine with BEP 52 built in and tested against libtorrent:
  - A v2-only torrent came back from a restart - or from applying
    Preferences, a recheck, a move or a tracker edit - as a different torrent,
    under the hash of its synthetic v1 model, at 0 % and unable to verify a
    piece. Hybrids came back in their v1 swarm only. Every `.torrent` add now
    goes through `v2::apply`, persistence's included (patch 0031), and a
    v2-only torrent keeps its real `.torrent` (`v2_torrents_are_still_v2_after_a_restart`,
    `a_v2_only_torrent_rechecks_complete`). Ones already restarted under
    0.4.9 or earlier need adding again.
  - The hash exchange counted proof hashes differently from libtorrent, which
    drops any answer with another count. A libtorrent peer asking us for a
    file's piece layer got a reject for any file of three or more pieces, and
    a v2-only magnet with a file over 512 pieces could not resolve from
    libtorrent. Now as libtorrent counts, single-hash requests included
    (`libtorrents_own_requests_are_answered`).
  - A v2-only magnet serves the piece layers it fetched, and stores them, so
    it seeds after a restart without fetching them again.
  - A hybrid `.torrent` without `piece layers` is accepted instead of refused.
  - Answering a peer's hash request no longer rehashes the whole file each
    time: the tree is built once, a reply is capped at libtorrent's 8192
    hashes, and a `proof_layers` of `u32::MAX` is refused instead of
    overflowing.
- Updated: 20 crates within their versions, and quick-xml 0.42 to 0.43, which
  needed no code changes.

**v0.4.9** works through the GitHub issues filed against 0.4.8, follows up a
colleague's review of the engine against other clients - two of its three
reports were real faults - and takes two fixes from rqbit's main branch that
are in no release yet.

- From GitHub requests, each on the desktop and in the web interface:
  - Text colours by torrent state (issue #44), on by default; see *What's
    included*. The colours are qBittorrent's, in a light and a dark shade each,
    and `--set color-downloading` and its five siblings override them.
  - `.!nT` on incomplete files (#43), off by default. librqbit names a file
    once, in `init`, so this is engine patch 0027: the storage renames a file
    as its last piece completes, and back if a recheck finds damage.
    Everything outside the storage that joins a file name itself looks under
    both names (`on_disk` in `session.rs`).
  - A file's priority before the torrent is added (#40), and a priority menu
    on a right-click in the details panel's Files tab instead of a cell that
    stepped through the levels one click at a time.
  - Downloaded and Uploaded as columns of the torrent list (#28), not only in
    the Overview tab.
  - Moving columns, by dragging a header or from its right-click menu, kept in
    `ui.torrent_columns`.
  - The selected torrent's name changed colour against the rest of its row
    (#42). The list draws its own cells now, which is also what made the
    state colours possible.
  - The title-bar speed did not match the torrents' (#45): it was the engine's
    session-wide estimate, a five-second average, so it lagged the rows. It is
    now the sum of the torrents' own speeds.
  - Windows Start menu (#46): the shortcut notifications need lived at the top
    level, beside the installer's NanoTorrent folder, so there were two
    entries. It now goes inside that folder, next to Uninstall; the old one is
    removed at the next start, and by the uninstaller.
- From a review of the engine against other clients:
  - A v2-only magnet could fail to download: the check that sets up its v2
    handling looked at the link after `normalise_magnet` had dropped its
    `btmh`. It reads the link as given now (`a_v2_only_magnet_gets_the_v2_interceptor`).
  - libtorrent 2.0.11 asks for a whole 16 KiB block at the end of a v2
    torrent, past the last byte. The engine dropped the peer for it, so
    libtorrent stalled short of the end. Patch 0028 answers exactly that
    request with the data followed by zeros, rate-limited at its full size like
    any other block; libtorrent then downloads and verifies every file.
  - The review also expected files of the same length in one v2 torrent to be
    refused as duplicate names, since their padding files are named by size.
    That did not reproduce: librqbit-core 9.1.0 already exempts padding from
    the check, and `equal_length_files_add_despite_matching_pad_names` keeps
    it so.
- From rqbit's main branch, after 9.1.0: adding many torrents at once could
  quietly skip some of them (patch 0029), and HAVE now goes out for
  every completed piece - anti-leech tools such as PeerBanHelper ban a client
  that leaves some out (0030).
- Changing the renderer offers to restart. A stop signal - a logout, a service
  manager, Ctrl-C - closes the window the way Quit does; with the web
  interface on, its server used to take the signal and the window carried on.
- On Linux the dialogs followed the desktop's light or dark setting rather
  than NanoTorrent's theme: every window has its own copy of Slint's palette,
  and only the main window's was set. Each dialog now takes the theme from
  `AppTheme` in `globals.slint`. Off Windows a dialog taller than the screen
  also ran off it, there being no work-area query; `clamp_to_screen` now
  asks macOS for the screen less its menu bar and Dock (`NSScreen`'s
  `visibleFrame`) and falls back to the monitor's height on Linux, and
  `whole_limit` keeps the limit to a height Slint sizes alike whether the
  window grows or shrinks to it - a fractional one left Preferences a pixel
  too tall, without Ok and Cancel, and blank after a tab switch.
- A dialog as tall as the screen allowed could still end under the taskbar
  or the Dock, because the system opens it lower down - Windows cascades it
  below and to the right of its owner, which on a 1024px screen also put the
  900px Preferences past the right edge. `clamp_to_screen` now moves such a
  dialog up and left until all of it is on the screen.
- The web interface's folder browser came up empty when the folder it starts
  in did not exist; it now starts at the nearest one that does.
- The web interface remembers a login that just passed, so the browser's
  Basic auth no longer costs a full Argon2 hash on every request, and its file
  tree comes from the same Rust code as the desktop's (`ui::filetree`) rather
  than a JavaScript copy.
- 27 translated strings that still said PicoTorrent say NanoTorrent; only the
  credit keeps the name.
- Every dependency is updated (96 crates; rusqlite 0.44, maxminddb 0.34), and
  `cargo audit` is clean.

**v0.4.8** moves the engine to librqbit 9.1.0, updates every dependency, and
fixes what a security pass over the network-facing code turned up.

- The patch set was re-cut by rebasing one commit per patch from pristine
  9.0.1 onto pristine 9.1.0, not by re-applying the files: `git apply` failed
  21 of 30, but the cascade hid that only four conflicts were real. 9.1.0
  caches a per-peer seeder flag that every bitfield change must refresh, so
  0010's BEP 6 `have all`/`have none` now goes through `update_bitfield` with
  the piece count. 0021's file had been a diff against its own earlier
  revision since it was committed; it is now whole.
- qBittorrent login (`auth::login`) checks the lockout and records the
  failure under one lock. On the blocking pool, parallel requests all passed
  the check before the first failure landed.
  `parallel_form_logins_cannot_outrun_the_lockout` fails with 20 of 20
  reaching Argon2 without it.
- The multipart scan uses `memchr::memmem` (already in the build, now named):
  the naive window search was O(body x boundary) on a boundary the client
  picks, before authentication.
- Web seed bodies are streamed and cut off past the requested length, the way
  the plugin HTTP client already did. Local IPC reads are bounded to 5 s and
  1 MB. The SID cookie is `Secure` under TLS; qBittorrent save paths must be
  absolute.
- From GitHub requests, each on the desktop, in the web interface and, where
  qBittorrent has it, in the compatible API:
  - The Add dialog: *Add to top of queue* (the new row goes in at 0 and the
    others shift), a *Stop condition* (metadata received, or files checked -
    the engine's `verify_paused` from patch 0026), and the free space on the
    disk under the save path (`GET /api/fs/free`). qBittorrent's
    `addToTopOfQueue` and `stopCondition` map onto the same two.
  - Add magnet link pre-fills from the clipboard, keeping only lines that
    parse as magnets (`clipboard_magnets`); the browser reads it with
    `navigator.clipboard`, which needs HTTPS or localhost.
  - *Show speed in title bar* (`ui.speed_in_title`), for the window and the
    browser tab.
  - Rename, start at login and window geometry, under *What's included*.
  - The title bar follows the theme on Windows and macOS, on the main window
    and every dialog: each window is created with winit's theme set to the
    app's (`modal::install_backend`). On Linux the window manager draws it.
  - A GPU renderer, opt-in (`ui.renderer`, `--renderer cpu|gpu`); see
    *Rendering*.
- `cargo test window_screenshots -- --ignored` draws every window offscreen
  into `images/tests/` (see `docs/BUILDING.md`), and Actions > Visual check
  (`.github/workflows/visual.yml`) runs it on Windows, Linux and macOS and
  photographs the real window on each runner's desktop, uploading both as
  artifacts. What those turned up:
  - The unsorted list came out of librqbit's `HashMap` in a different order
    on every start; `Session::torrents` now returns it in queue order.
  - Dialogs sized to their content still drew a scrollbar over a sub-pixel of
    rounding; the bar now appears only when the screen clamp cut the window
    short. About's description and credit wrap instead of pushing out a
    sideways bar under wider fonts, and the Preferences caption column is
    220px, not 190, so the longest English captions fit with DejaVu.
  - The test target did not compile on macOS: the icon-size test imported a
    constant `toast.rs` configures out there.
- Tested by hand on a Windows 11 VM, which found three more:
  - Renaming the folder after the display name meant the folder no longer
    matched the name it was looked up by. The folder goes first now, and one
    that holds nothing but the torrent's own files counts as its own, so a
    torrent renamed once stays renameable.
  - The light theme still got a dark title bar: winit re-applies the system
    theme unless the window was created with one, hence the attributes hook.
  - Start minimized did nothing: Slint creates the native window lazily and
    its `set_minimized` before then is a no-op, so the minimize now waits for
    the window to exist (`modal::minimize_once_created`).

**v0.4.7** gives the Add dialog's folders a checkbox (issue #31), adds an
optional qBittorrent-compatible API, fixes five quiet bugs and removes about
1,000 lines found by an over-engineering audit.

- The qBittorrent API (`src/webui/qbt.rs`, described under *What's included*)
  is one module mounted at `/api/v2` ahead of the `/api` scope, and only when
  `webui.qbittorrent_api` is on. Its session table doubles as the switch:
  `require_auth` looks for it in the app data, and without it there is no
  cookie door and no unauthenticated login path at all. One handler takes
  `{scope}/{action}` and runs the whole call on the blocking pool; GET reaches
  only the reads. Bodies are read whole (8 MB cap) and parsed as
  form-urlencoded or multipart by hand - the multipart case is one shape,
  already in memory, which did not justify `actix-multipart`.
- File rows used their place in the list as the file's index. The list leaves
  padding files out unless they are shown, and priorities and "open file" use
  the torrent's own numbering, so on any torrent with padding files - every
  hybrid - a priority set from the Files tab, the browser or a plugin could
  land on the wrong file. `FileEntry` now carries the torrent index.

- Folder checkboxes set every file under that folder, at any depth; All and
  None do the same for the whole torrent. Both go through one callback,
  `include-files(folder, on)`, with an empty folder meaning the whole torrent.
  A folder's state - ticked, unticked, or partly ticked with a dash - is
  worked out in `AddBatch::redraw` from the unticked set, which stays the only
  state, so nothing new can disagree with what Add reads. Slint's CheckBox has
  no third state, so the dash is drawn over it.
- `seeds_total` was a copy of `seeds_current`, and `peers_total` counted every
  address ever seen. Both now take the highest seeders/leechers figure any
  tracker reported (`tracker_stats_snapshot`), falling back to the connected
  count.
- File ordering lives in a torrent's running state, which every start
  recreates, so it was lost on pause and resume. The 1 s scan task now
  re-applies stored priorities whenever a torrent goes live (`LiveStarts`).
- Preferences reloaded its fields when opened again while still open, which a
  quick second click does; `apply_language` skipped three dialogs because the
  dialog slots were listed twice and had drifted (now one `for_each_dialog!`).
- actix-http 3.22.0 for RUSTSEC-2026-0553. `--webui-set` and four web API
  routes nothing called are gone; `--set web-*` covers every web setting.
- The audit's cuts: one forget-and-re-add helper in place of four copies, one
  `ConfirmDialog` for the database and portable prompts, `FileEntryRow` for
  the Add dialog too, one column table, serde on the session's peer and
  tracker rows instead of copies for the web API, `percent-encoding` and
  `quick_xml::escape` in place of hand-written encoders, and the pass-through
  wrappers inlined.

**v0.4.6** fixes three things that were broken without saying so: opening a
file from the macOS Finder, upload totals across a restart, and unencrypted
incoming peers.

- macOS opens a double-clicked file, or a clicked magnet link, by sending an
  Apple event to the application delegate, not by putting it on the command
  line - and winit's delegate does not implement `application:openURLs:`. AppKit
  fell back to its document machinery, found no document class for a
  .torrent and reported that it could not open files of that type.
  `ui_slint/macos_open.rs` adds the method to winit's delegate class at run
  time (then sets the delegate again, because AppKit records what a delegate
  answers when it is set) and passes what arrives to `ipc::hand_over`: the
  same queue a second launch forwards its argv into, so from there it is the
  path every platform takes. The Info.plist also declares
  `org.bittorrent.torrent` as an imported type, which nothing in macOS does,
  so a Mac with no other torrent client still associates .torrent files.
- Per-torrent upload totals are persisted on exit, before a settings change
  rebuilds the engine, and every ten seconds. `stop()` never wrote them, and
  the in-tick write waits for a megabyte of movement, so a torrent that moved
  less came back short after every restart. A total also only advanced when
  something folded the engine's session counter into it, which happened only
  in `torrents()` - so a headless run, or a window in the tray, lost the lot.
  `flush_uploads` folds every torrent's live counter first and then writes;
  the share-limit guard's ten-second wake-up calls it too. Checked end to end:
  two headless copies on loopback, one seeding 600 KB to the other, the
  seeder stopped - 0 bytes stored before, 614,400 after.
- `IncomingMseTransform` peeks 20 bytes to tell a plaintext handshake from an
  MSE key, then replays them through a `Cursor` chained to the socket. A
  chain's first read returns only the cursor's bytes, and librqbit reads the
  handshake with a single read and fails on anything under 68 - so every
  plaintext incoming peer was dropped with "expected at least 48 more bytes".
  The replayed prefix is now topped up to a whole handshake first
  (`whole_handshake`), in the encrypted path's initial payload as well.
- Dependencies: `cargo update`, plus rusqlite 0.43, rfd 0.18 and maxminddb
  0.33, none of which needed a code change. pin-utils (via Slint's `spin_on`)
  joins the unmaintained-crate notices in `.cargo/audit.toml`.
- Packaging: the metainfo's screenshots pointed at files that never existed
  and its release list stopped at 0.3.4; both are fixed, the .deb and .rpm now
  install it, and `metainfo_lists_this_version` fails `cargo test` when a
  version bump forgets its entry. The Release workflow also attaches a
  `cargo vendor` tarball for offline builds, and a new Publish workflow sends a
  published release on to itch.io (and the AUR, switched off for now), as
  `deploy.conf` says.

**v0.4.5** adds `--headless`: the desktop build runs without a window on all
three platforms, which until now took a separate `--no-default-features` build.

- `--headless` is a runtime switch over the same loop the windowless build
  always had (`run_headless` in `main.rs`), which now also does that build's
  missing work: a one-second tick applies the queue limits - previously
  enforced only by the window's refresh, so a headless build ignored them -
  takes the arguments a later launch hands over through `ipc`, and prints
  what the window would toast (added, finished, failed).
- It stops on SIGTERM and SIGHUP as well as Ctrl-C, and on Windows on
  Ctrl-Break and the console closing. The windowless build stopped on Ctrl-C
  alone, so `systemctl stop` ended it uncleanly.
- No message box in a headless run - a startup failure prints and exits 1 -
  and no Start-menu shortcut for notifications it never shows. A second
  `--headless` on a profile that is already running exits 1 instead of
  handing itself over.
- `nanotorrent-cli.exe` claims Ctrl-C for itself while it waits, so the prompt
  comes back after the child has saved its state rather than before.
- A headless run logs to stderr as well as the file - one `EnvFilter` over a
  file layer and a console layer - and `--log-level` sets the filter for a
  run in either mode: a level, or a `RUST_LOG`-style filter, checked before
  anything starts.
- The window repaints in full when it comes back from minimised or the
  tray. Skia's software surface draws only what changed and presents only
  those rectangles, and Windows discards a window's pixels after a long
  minimise - so a restored window showed what was behind it wherever nothing
  had changed. Slint has no public full-repaint call; the modal timer flips a
  1/255-alpha overlay (`repaint-all`) that covers the window.
- Closing the window now stops the session. `ui_slint::run`'s doc said the
  caller would, and since v0.2.0 none did: the window exited with the engine's
  resume state as of its last periodic save, and `session.running` was only
  ever written by a headless build. `run_ui` stops it once the event loop
  returns, which every way out of the window - X, File > Exit, the tray -
  goes through.
- A relative file name passed to a running copy (`nanotorrent a.torrent` from
  a terminal) is made absolute before the hand-off (`ipc::forwardable`). The
  running copy has a working directory of its own, so the file was looked up
  there - not found, or a different file of the same name.
- Dependencies updated to their latest releases, including rusqlite 0.41,
  whose `serialize` and `commit_hook` now take `&mut Connection` - so
  `Inner::flush` in `core/database.rs` takes `&mut self`. The libc 1.0 and
  rustls 0.24 lines are pre-releases and were left alone. Three more
  unmaintained-crate notices (zvariant, zvariant_derive, zbus_names, under
  Slint and notify-rust) are listed in `.cargo/audit.toml`.
- A second over-engineering pass: about 1,200 lines fewer across the GUI,
  engine, web interface, plugins and core, no dependency added (Rhai's `serde`
  feature replaces a hand-written JSON-to-`Dynamic` converter). v2 metadata is
  now read with `core::bencode` - which gains an `int` reader and refuses a
  dict whose key is not a string - so the file tree walk inherits its
  nesting limit. The dialogs share a `Dialog` base and a `Screen` global, the
  Preferences tabs a `Pane`, the menus a `MenuPanel`; menus tick their
  current entry with `MenuRow`'s own `checked`.
- Behaviour that changed with it: the Remove, migration and migration-progress
  dialogs now block the main window like every other dialog; the GeoIP
  download goes through the configured proxy (it used `reqwest::get`, which
  ignored it); a qBittorrent import reads magnets the way the session does,
  so base32 and v2-only links import instead of being reported unreadable;
  the web interface's unused `playlist.m3u` route and the drive list in
  `/api/fs/roots` are gone, and `/api/fs/list` returns folders only.

**v0.4.4** closes a pre-login denial of service in the HTTPS web interface,
makes a ratio limit stop torrents at the ratio it shows, gets the AppImage
starting on a minimal system, and moves v1 torrent creation off librqbit.

- v1 torrents are built by `torrent_create::build`, like v2 and hybrid.
  librqbit's creator listed a folder in `walkdir` order (filesystem order, so
  the same folder could hash differently on two machines), unwrapped
  `OsStr::to_str` (a non-UTF-8 name panicked the hashing task and left the
  dialog busy forever), and appended `sha1("")` when the total was an exact
  multiple of the piece length - one hash too many. Where its output was
  right, ours is byte-identical, and a test holds it to that;
  another verifies every piece independently through the engine's parser,
  and the info hashes of a fixed folder are pinned for all three versions. Auto piece size is now
  `auto_piece_length` for v1 too, not a flat 2 MiB.
- Engine patch 0026, `verify_paused`. Patch 0016 defers a paused add's storage
  and check, which is right for a restore; but every re-add (recheck, Set
  location, move, tracker edit) forgets the torrent first, which deletes its
  bitfield, so a paused one came back at 0% and unchecked. Re-adds now check
  while staying paused, and the Initializing -> Paused transition releases
  write handles the way 0021's `pause` does.
- The lifecycle scan took its baseline on its first tick, a second after
  startup, so a torrent added in that second - the one a double-clicked
  .torrent launches the program with - never raised `TorrentAdded`. The
  baseline is now the restored set, taken when the scan is spawned.
- `Session::torrent` passed an empty label table, so a plugin's `torrent()`
  and `torrents()` always saw `label: ""`. `Session::label_names` fills it,
  and the web API uses the same call.
- The silent first-run copy of `%LOCALAPPDATA%\PicoTorrent` is gone. It
  predated v0.1.0, and on a machine with the original C++ PicoTorrent it
  copied that program's database wholesale; File ▸ Migrate from ▸ PicoTorrent
  does the job on request, settings included.
- Migration `20261008000000` drops the eight `webui.*` tuning rows that have
  been constants since v0.4.0, and `every_setting_of_our_own_is_read_somewhere`
  fails the build's tests if a NanoTorrent setting is ever left unread again.
- `session_live_tests.rs` drives a real `Session` in a scratch profile with no
  network: create and seed every version, pause/resume/remove, labels, restart
  (state kept, nothing re-announced), recheck, move storage, set location.

- The share-limit guard measured the ratio by the engine's own upload counter,
  which covers only the current session - every launch, and every settings
  change (which rebuilds the engine), starts it again at zero. v0.4.1 moved the
  ratio *column* to the persisted all-time total and left the guard behind, so
  a torrent showing 3.90 against a limit of 2.00 kept seeding until a single
  session had uploaded twice its size. The guard now folds the live counter
  into that same total (`share_reading` in `bittorrent/session.rs`), which is
  safe to do alongside the list's own fold because of the watermark. Anything
  already past its limit gets its action within ten seconds of the first
  launch - which for "remove with data" means removed, files and all.

- The web interface serves HTTPS as HTTP/1.1 only. actix-web's TLS support
  switches on HTTP/2 through h2 0.3, which queues empty DATA frames without
  limit (RUSTSEC-2026-0258) - reachable before authentication by anyone who
  can reach the port. The fix is h2 0.4, which actix-http does not take, and
  0.3 never got a backport. So actix's `http2` feature is off, TLS comes from
  actix-http directly, and the HTTPS listener is assembled from actix-server
  and actix-http by hand with the same limits as before: h2 0.3 is no longer
  in the build at all, and the advisory is gone from `.cargo/audit.toml`
  rather than ignored there. Browsers choose HTTP/1.1 by themselves.
- winit loads `libxkbcommon-x11` with `dlopen()` only when a window opens, so
  linuxdeploy - which follows the binary's ELF dependencies - never bundled
  it. Where the system did not have it either, the AppImage quit at once with
  "Library libxkbcommon-x11.so could not be loaded", which is how the AppImage
  catalog's test saw it. It is bundled now along with `libxcb-xkb`, which it
  needs, and the release build proves it: it removes the system copy, starts
  the AppImage on Xvfb and waits for its window.
- Two rounds of dependency updates, all within their current versions, and
  the GitHub Actions on their current majors (checkout v7, upload-artifact v7,
  download-artifact v8, Store publisher v1.4).

**v0.4.3** lets a magnet in before its metadata has arrived, and gives
portable mode a switch.

- The Add dialog opens at once for a magnet, as it does in qBittorrent, and
  fetches the metadata while it is up: the file list fills in if it arrives,
  and Add does not wait for it. It used to wait up to ninety seconds with only
  a toast on screen, and a magnet nobody answered in that time never got a
  dialog at all.
- A magnet added without its metadata is in the transfer list straight away as
  **Downloading metadata** - from the dialog, the web interface, a plugin or
  the command line alike. It can be stopped, started and removed like any
  other torrent, and one still waiting at exit carries on waiting after the
  next start. librqbit only creates a torrent once the info dictionary is in
  hand, so until then the row is the session's own, not the engine's.
- `nanotorrent --portable` keeps the profile beside the program from then on,
  by writing a `portable.txt` there - so it stays portable however it is
  started, not only from the shortcut that passed the flag. Before, portable
  mode existed but only for those who knew to create that file by hand. See
  [Portable mode](#portable-mode).
- The first start of a new portable copy offers to copy the existing profile
  across, once. An encrypted profile is copied unencrypted, because its key
  only opens it on the Windows account that made it.
- A portable copy runs alongside the installed one instead of handing every
  launch to it: the single-instance channel is now per profile. An AppImage
  keeps its portable profile beside the `.AppImage` file, and a macOS copy
  beside the `.app`, rather than inside a folder that is read-only or
  temporary. A folder that cannot be written to, and the Microsoft Store
  version, say so instead of quietly using the normal profile.
- The Windows installer's information page reads properly. It is generated
  from this file, and raw `<img>` tags, a screenshot gallery of image tags,
  literal asterisks and misaligned bullets no longer come through.
- Microsoft Store submissions run from Linux too: `pwsh
  installer/store-submit.ps1` has GitHub Actions build the package
  (`store-msix.yml`) and does the rest locally. See
  [docs/MICROSOFT-STORE.md](docs/MICROSOFT-STORE.md).
- Under the hood: `rustls-pemfile`, unmaintained, is gone - rustls parses the
  PEM itself - and a round of dead code and duplicated helpers was removed.

**v0.4.2** is the Microsoft Store build behaving like the installer one, and a
hybrid torrent reporting both of its swarms.

- Notifications appear from the Store build. It announced itself under a name
  Windows had no registration for, so every toast was addressed to nobody; a
  packaged copy now uses the identity its manifest already carries.

- The Store build no longer offers a "Set as default for .torrent files &
  magnet links" button that could not do anything — inside the package those
  writes go somewhere the shell cannot read. The package declares the
  associations itself, so the button was redundant rather than broken.

- A hybrid torrent's Trackers tab shows both swarms. It always announced to the
  v1 and v2 swarms both, and the engine always recorded each announce under the
  hash it was made with; the tab only ever asked for the primary. The v2
  announce now gets its own rows, kept separate rather than summed — a client
  in both swarms announces to both, so adding them would count it twice.

- In the web interface a size like "392.91 MB" is no longer trimmed to fit its
  column: `table-layout: fixed` gives a column exactly what it is told, and it
  was told 90px.

- The Overview's Pieces bar is a map, not a progress bar. One column per piece
  - one per piece exactly, until there are more pieces than the bar has pixels
  - lit where that piece is held, with pieces currently being requested drawn
  in their own colour. Drawn as an image rather than a row of rectangles
  because a torrent can have six figures of pieces; the held half reads the
  engine's bitfield through the already-public `with_chunk_tracker`, the
  in-flight half needed engine patch 0025.

- **Migrate from another client.** File ▸ Migrate from reads an existing
  qBittorrent, µTorrent, BitComet or Transmission profile — alongside
  PicoTorrent, which it already did — and brings the torrents across with
  their save paths and labels. A client with no profile in the usual place is
  still offered: picking it opens a folder chooser, which is how a backup — or
  an install somewhere unusual — is imported. `Source::resolve` is
  deliberately forgiving about which folder that is: the profile itself, the
  folder it sits in, the client's folder inside it, and (for PicoTorrent,
  whose profile is a single `.sqlite`) the database within. A folder holding
  none of those markers is refused before the confirmation dialog, not after.

  Nothing is copied or moved: the data stays where the other client left it,
  and the engine rechecks it to recover the progress. Three of the four keep
  their state in bencode (`src/core/bencode.rs` is the shared reader);
  BitComet's XML schema is not documented anywhere public, so its save path is
  found by heuristic and the torrents themselves come from the `.torrent`
  files, which are an ordinary format.

  One trap worth naming: µTorrent's `path` includes the torrent's own name, so
  the save path is its parent — using it as-is buries every torrent a folder
  deep. Transmission's `destination` is already the parent and is used as-is.

  The run reports progress and can be cancelled — during the scan as well as
  the import, since reading a large profile is thousands of file reads and
  used to have to finish first. Cancelling rolls back the torrents it added,
  the settings it overwrote and the labels it created. Files on disk are never
  touched. Purging the existing list is the one step Cancel cannot undo, and
  the dialog says so.

  Removals go through `Session::remove_many`, which renumbers the queue once
  rather than after each torrent. `remove` renumbers every remaining torrent,
  which is right for one and quadratic for a list: rolling back ten thousand
  was removing them at about one every five seconds. A second quadratic cost
  remains in the engine — `session_persistence::delete` flushes the whole
  session file per call — so a purge of many thousands is still slow.

  While a migration runs its per-torrent notifications are suppressed and a
  single one at the end reports the total. The suppression ends on three
  consecutive quiet ticks rather than when the worker returns: `add_torrent`
  returns as soon as the engine accepts a torrent and `TorrentAdded` follows
  later, so the first tick after the worker finishes is quiet only because the
  backlog has not arrived yet.

- Slint 1.18.1, and a round of dependency updates. `notify-rust 4.18.1` no
  longer pulls `tauri-winrt-notification 0.7`, which took a duplicate `windows`
  0.61 tree with it — ten crates out of the build, and one `windows` version
  instead of two. Its Windows backend is not a loss: `core::toast` is
  hand-rolled there for the AUMID dance, and the `notify_rust` call sites are
  macOS and Linux only.

**v0.4.1** is the things 0.4.0 got wrong, and the web interface catching up.

- Your ratio no longer resets when you change a setting or restart.

- More video players: Media Player, MPC-HC, PotPlayer, SMPlayer, Celluloid,
  IINA and Elmedia Player. Only the ones your system has are offered, and if
  one cannot be found you are asked where it is.

- Trackers are announced by tier, as the torrent asked - a backup tracker is
  kept as a backup.

- Removing a torrent, and changing or removing a tracker, ask first. Each
  question can be answered once and remembered.

- Importing from PicoTorrent asks first, can clear the current list and bring
  its settings over, and says what arrived, what was already here and what
  failed.

- The web interface catches up with the app: file trees with an icon per type,
  tabbed Details, icon buttons that size their own column, and no sideways
  scrollbar.

- Plugins can carry their own icon, and their Open and settings buttons are
  always shown.

- Over HTTPS the web interface could not change anything: every button came
  back refused. A modern browser speaks HTTP/2 to it, which sends no Host
  header, and the check that keeps other sites out was reading only that.

- Its toolbar folds into the menu as the window narrows, instead of wrapping
  onto more and more lines, and a setting's caption is trimmed to fit with the
  whole of it on hover.

- A plugin window opened in the web interface stays there, rather than also
  appearing on the machine running NanoTorrent.

- Background errors are translated, and the web interface names a torrent's
  state in your language instead of in English.

- The address the release check asks is fixed in the program rather than being
  a setting, so nothing that can write a settings file can redirect it.

Two of those are worth a sentence more. The ratio was never persisted - it was
read from a counter the engine started again every time it was rebuilt, which
any settings change did, so changing something unrelated set every torrent back
to 0.00. And the announce list was being flattened before it reached the
announcer, so tiers existed in the Trackers tab and nowhere else; a torrent
naming a backup tracker announced to it alongside the rest rather than keeping
it in reserve. BEP 12's own wording on that is ambiguous, and
`vendor/librqbit/PATCHES.md` records which reading this takes and why.

**v0.4.0** is most of the world, one file handle held too long, and plugins
that can finally do something with a file.

**76 languages, up from 41.** The 35 additions are Albanian, Amharic,
Azerbaijani, Basque, Belarusian, Bengali, Bosnian, Burmese, Filipino, Galician,
Gujarati, Hausa, Icelandic, Irish, Kannada, Kazakh, Khmer, Lao, Macedonian,
Malay, Malayalam, Maltese, Marathi, Mongolian, Nepali, Persian, Punjabi,
Slovenian, Swahili, Tamil, Telugu, Thai, Urdu, Uzbek and Welsh — chosen from
what Windows itself ships a UI in, which is the honest test of whether a
desktop client in that language has anyone to read it. Regional variants of
languages already present were deliberately left out: `fr-CA`, `es-MX` and
`en-GB` would be new files saying almost exactly what `fr-FR`, `es-ES` and
`en-US` already say, and a translation nobody maintains is worse than no
translation. The language list is generated from `lang/`, so the picker, the
embedded table and the MSIX manifest cannot disagree about what exists.

**Plugins can draw on a file, and start a program.** The API grew the fifteen
calls it was missing against what the web interface could already do — the file
list, the peer list, trackers and tracker editing, share limits, queue moves,
per-file priorities, `set_location`, `add_torrent_file`, `dht_nodes`,
`listen_port`, `magnet_uri` — on the rule that anything an authenticated web
client can do, a plugin can do under a granted permission. Then two things that
were not on that list at all.

`ui_file_menu` lets a plugin put items on the context menu of a *file*, in the
details panel and in the browser alike, with `on_file_menu(id, hash, index,
name)` telling it which item was used and what it was used on. It is the only
place a plugin draws outside its own window, and it is the smallest shape that
works: items, no submenus, no icons, no say in where they go, each labelled
with the plugin's name so an item reading "Verify your password" is visibly
somebody's.

`execute` is `run` and `open`, and the documentation used to say it would never
exist — that no prompt makes "execute arbitrary programs" a decision anyone can
sensibly consent to. What changed is not that argument but who is being asked.
A permission declared in the header, read without running the script, shown in
plain language, held until approved, held again when the script edits its own
header, and logged on every use is the same consent the other ten rest on.
Refusing it did not make plugins safer: it made the useful ones impossible and
pushed people to run their scripts outside NanoTorrent, where nothing is
declared, approved or logged at all. Nothing is shelled out — the program and
each argument are passed separately — so a filename out of a torrent cannot
become a second command however it is spelled. File reading and file writing
are still not offered.

`stream_url(hash, index)` is what makes the pair useful together: a plugin with
`execute` could start VLC but had nothing to give it — it cannot read the web
interface's port, cannot tell whether it is switched on, and must never be
handed the password. The host builds the URL and mints a token scoped to one
file; the plugin passes the string along. It returns `""` when the web
interface is off, which is the honest answer and the one to check.

**Security fixes.** Cross-site requests can no longer change anything; a torrent
naming a Windows drive prefix as a folder is refused; a filename can no longer
inject a line into a playlist; the login lockout counts guesses rather than any
request without credentials; the proxy password is no longer read back over
HTTP. `cargo audit` runs clean - the one ignored advisory says why in
`.cargo/audit.toml`.

**Plugins bring their own translations.** A plugin's strings live in
`<plugin>_translations.json` beside its script, read by `t("key")` - no
permission, because it is the plugin's own file. Falls back to English and then
to the key, so a half-translated plugin shows no blank controls, and the
language is read per call so a plugin follows Preferences without reloading.
Messages take `{0}` and `{1}` rather than being concatenated, because word order
is exactly what differs between languages. All three shipped examples have no
English left in their scripts and each carries a catalogue for all 76 languages.

**Leaner.** axum was being compiled in although no axum route was ever served -
six crates gone. Eight web-interface tunables that were constants for a reason
are constants again. The browser remembers its own column and chart widths
rather than asking the server to.

**The Files tab has a selection, a keyboard and a menu of its own.** Clicking a
file selects it - one at a time, because the two things a file row does, its
priority and its include tick, are per-file already and a multi-selection would
have nothing to act on. Up and Down walk the list, Home and End jump to its ends,
Enter or Space folds the folder under the cursor. It is a second focus scope
rather than an extension of the torrent list's: both lists are on screen at once,
so the arrow keys belong to whichever was last clicked in.

Right-clicking a file always opens a menu now. It starts with **Open file**,
which hands the file to whatever this system opens it with, and plugin items
follow under a separator - previously the menu existed only if a plugin had put
something in it, so on a stock install a right-click did nothing. Plugin items
also read "Player: Play" rather than "player: Play": the name is a file stem and
the menu is not the place to show one raw.

**Folders fold in both file lists.** The details panel's Files tab and the Add
torrent dialog both built a tree already and neither could close one, so a
season of episodes in a folder was a wall of rows between you and the next
folder. Clicking a folder row now folds it, in the window and in the browser -
where the two lists were not trees at all, only full paths, and now are.

The state moved out of the widget to do it. The Add dialog kept its include
ticks in the Slint model and read them back when you pressed Add, which worked
exactly as long as every file had a row: fold a folder and every file inside it
would have been dropped from the torrent. The ticks and the folds are Rust's
now, and the model is what it should always have been - a picture of that, redrawn
whenever it changes. Folding is a view and nothing else: a file inside a shut
folder keeps its priority, its tick, and its place in what gets added.

**The torrent list takes the keyboard.** Up and Down move the selection a row at
a time, Home and End jump to its ends, and the list scrolls to follow - a
ListView does not chase a selection it did not make, so that last part is
arithmetic off a fixed row height rather than something the widget offers.
Clamped rather than wrapped at both ends: a list that jumps from the last row to
the first loses the user's place, and holding Down to reach the bottom is the
ordinary way to use it.

**A finished torrent kept its files locked.** An archive or a video in the
download folder could not be opened until NanoTorrent was closed, and stopping
the torrent did not help. Nothing was locked in any byte-range sense; the
engine simply opened every file for writing when the torrent started and never
let that handle go. Our own handle is permissive, so the conflict is the other
way round: a program that opens a file with `dwShareMode = FILE_SHARE_READ` —
the share mode archivers and media players overwhelmingly use — is saying
"others may read this, nobody may write it", and an existing `GENERIC_WRITE`
handle contradicts that, so Windows fails *their* open with a sharing
violation. Pausing looked like it should help and didn't, because the call that
hands the storage over to the paused state **moves** the open handles into the
new owner rather than closing them. Files are now reopened read-only the moment
nothing is going to be written to them — on finishing, on starting up already
complete, and on pause — and write access is taken back automatically if it
turns out to be needed: a re-check that finds corruption, a file newly
selected, a stream of a file that was not selected. Every write goes through
one accessor, so nothing has to predict which of those will happen.

**v0.3.7** is two bugs about where a torrent goes and who gets asked first.
Both had the same shape: a feature that existed, was documented, and was never
actually reached.

**Magnet links skipped the Add dialog.** Preferences has a "Skip 'Add torrent'
dialog" setting, and a magnet ignored it in the unhelpful direction - a link
clicked in a browser went straight into the session and started downloading,
with no say over the save path or which files were wanted. The resolver that
fetches a magnet's metadata so the dialog can show a real file list had been
written for exactly this and had **no callers**: `.torrent` files went through
the dialog, magnets went around it. Both kinds now go through one function, so
the setting means the same thing for both. Fetching metadata from the swarm is
not instant, so the wait says so on screen rather than looking like nothing
happened, and a magnet nobody answers for is added anyway - it can be seen and
stopped in the list, which is better than vanishing.

**A torrent with several files emptied itself into the save path.** The engine
decides the containing directory in one place - one file goes straight into the
folder, several get a directory named after the torrent - and that code only
ran for its own default folder. NanoTorrent always names a folder, which took
the other branch of the same match and was used verbatim, so a season of
episodes arrived loose beside everything else already there. Nothing failed;
it just looked like that was where they belonged. The rule now applies to an
explicit folder too, and only for a **fresh add** - every other add in the file
is a re-add pointing at data that already exists and must use its folder
exactly as given. A folder already named after the torrent is left alone, or
the data would sink a level deeper on every re-add.

The two releases before it were feature work: **v0.3.5** brought share limits,
alternative speed limits on a schedule, queue order from the toolbar, per-file
priorities, tags, a watched folder, tracker editing in announce tiers, an
encryptable settings database, and import from an existing PicoTorrent
install. **v0.3.6** was performance: the torrent list and the details panel
were rebuilding their models once a second, which Slint reads as "everything
changed" and repaints in full. They now set the rows that actually differ,
which is most of the difference between 46% of a core and 14%.

**v0.3.4** is about the web interface being live rather than polled, and about
one bug that had been quietly undoing people's downloads.

**Paused torrents were re-creating their files on every start.** Restoring a
session adds every torrent paused and then resumes the ones that were running -
but the storage layer opened, and created where missing, every file of every
torrent before any of that was decided. For a torrent whose data had been
deleted or moved to another drive that did real damage: the empty files it had
just made failed the fast-resume validation, the bitfield was thrown away, a
full check found nothing, and a finished torrent came back at 0% with a folder
of empty files where the download used to be. A torrent added paused now gets
its storage object without its files, and does no disk I/O at all until it
starts - at which point the files are created and the check that verifies them
runs, which is where it belonged (engine patch 0016).

**The web interface stopped polling.** It asked for the whole state four times a
second, and every one of those requests paid for an Argon2 verification of the
Basic auth header - deliberately slow, about 21ms against 0.8ms for the work
itself. A stream costs that once, at connect. Server-sent events rather than a
WebSocket because a browser cannot set headers on a WebSocket handshake, so
Basic auth does not carry: SSE is an ordinary GET, it reconnects by itself, and
it needed no new dependency. Measured over twenty seconds: 703ms of processor
time polling, 188ms streaming, 94ms sitting idle. A **connection indicator**
shows whether the stream is up, going red and recovering on its own without a
reload, and both the window and the page now show **how many web clients are
connected**.

The torrent list there gained **pagination** - 100, 250, 500, a number of your
own, or all of them - with **sorting that applies across every page** rather
than only the one on screen.

**Preferences** was rebuilt to match the window it belongs to: the same tab
strip as the details panel, with an icon on each tab, a strip that scrolls
sideways when a language's words are too long to fit, a wider window so the
dropdowns are not cramped, and scrollbars that no longer draw over the tabs or
the content. It also shows the language you actually chose, which it had not
been doing, and every open window now re-translates when you press Ok instead
of only the main one.

**The details panel** fills when you click, not up to a second later. It was
only ever filled by the refresh tick, so switching torrent left the previous
one's peers and trackers on screen until the tick came round; switching tab did
the same. A **loading overlay** covers the panel while it fills, with clicks
disabled until it is done.

**Windows now close.** Dialogs were hidden and kept, so the second time you
opened one it appeared instantly, with none of the shell's fade and whatever
state the last open had left in it. They are dropped when they close, and every
route out of a dialog goes through the same rule.

Also: **Help > Plugin API documentation** now links straight to the Rhai API
reference, in all 76 languages.

**v0.3.3** is about not leaking, and about the web interface catching up with
the window.

**Strict network mode** is the headline, and it is a switch that says *stop
rather than leak*. Binding to a VPN interface or pointing at a SOCKS proxy has
always been a preference rather than a guarantee: the parts that cannot honour
it carry on regardless, and on a torrent client those are the loudest ones. DHT
and uTP are UDP and neither has any proxy code; local peer discovery is LAN
multicast; UPnP, NAT-PMP and PCP talk to the router. Leave them running behind a proxy and the
client announces its real address on every torrent while the settings screen
says "proxy". Strict mode switches off whatever the chosen protection cannot
cover, **refuses to start** if the named interface is not there, and **pauses
every torrent** if it disappears while running. The status bar shows the proxy
and the binding, and turns the interface red when it has gone.

Binding to an interface also now works on **Windows**, where it never had.
librqbit implements it as `SO_BINDTODEVICE`, which does not exist there, so the
whole feature was Linux and macOS only and any Windows user who set one got
*"binding to device is not supported on your OS"* and an application that would
not start. Windows binds the interface's *address* instead — a real restriction
under the strong host model, not a hint (engine patch 0014).

**A security fix.** A malicious `.torrent` could write outside the download
folder on Windows. The traversal check everyone tests for rejects `..` and path
separators, and it does; what it does not reject is a drive prefix, and
`PathBuf::push` throws the whole buffer away when the pushed path carries one.
A file named `C:evil.txt` therefore passed validation and then landed relative
to the current directory of drive C — next to a portable install, a
DLL-planting primitive. Engine patch 0015 refuses any relative path whose
components are not all plain names, at the storage layer, so it covers magnets
too. Demonstrated against a real session before and after.

**The web interface** was a list with an add button. It now has the desktop's
toolbar — add magnet, add torrent, remove, resume, pause — with **multi-select**
by ctrl-click and shift-click, the same **speed charts** as the window (sharing
their width, so a chart is the same size in both places), **resizable columns**
whose widths are stored server-side rather than in one browser, and
**drag-and-drop** for adding torrents. Adding several at once already worked;
now it is findable.

**Plugins reach the browser.** A plugin's window is state held by the plugin
host, not by the desktop window, so the browser renders the same surface from
the same data. A `.rhai` plugin written for the desktop appears in the web
interface unchanged and needs no extra permission — the shipped RSS reader
works there as it does here. The web interface can also list every plugin and
switch it on or off, but deliberately **cannot approve one**: consent to what a
script may reach is given at the machine it runs on.

**A brute-force lockout** for the web interface, configurable at last: how many
failed logins, over what window, and how long the address is then refused
(five in sixty seconds, then an hour, by default). It counts per address, so
nobody can lock the owner out by hammering it, and the window and the block are
separate settings — one number for both forces a choice between a long lockout
and a long memory for stray typos.

Fixed: dialogs could open **taller than the screen** with no scrollbar. The
clamp measured the window before it existed, so on a 200% display it computed a
limit twice the height of the monitor and never engaged. Preferences also sized
every tab to the tallest one, and the plugin window was the only window with no
clamp at all.

**v0.3.2** gives plugins something to work with. 0.3.1 shipped a host that could
watch torrents and drive them, which is enough for a script that tidies up after
a download and not enough for anything that has to look outside the client. A
feed reader was the case that showed where the edges were: it needs the network,
somewhere to keep a list, and a window — and the host had none of the three.

So there are three more permissions. **`network`** is one function, `http_get`,
capped at 4 MB and thirty seconds and limited to http and https, so the
permission to contact servers cannot quietly become permission to read the disk;
with `add` it also gets `add_torrent_url`, because a feed listing `.torrent`
files rather than magnet links is the ordinary case. **`data`** is a 64 KB
key/value store of its own, namespaced per plugin, so a plugin can remember
something across restarts. **`ui`** is the visible surface, and it is three
things a plugin opts into one at a time.

A **window**: a title, an optional text field, a row of buttons, and one or two
lists — a main list, and above it an optional second one for when the main list
shows the contents of something you pick, like a feed. Which row is current is
the plugin's to say rather than the window's, so the two can never end up
disagreeing. A **menu of its own** in the menu bar, next to File, View and Help,
titled by the plugin and filled by it. And a **cog on its row in Preferences**,
for a plugin that will not do anything useful until it is set up — which is
what that means, not a second way to open a window, so it stays worth noticing.

One dropdown per plugin, capped at twenty items, and the first half of that is
structural rather than checked: a plugin holds a single menu, so declaring one
twice replaces it instead of adding a second. There is no arrangement of calls
that puts two of a plugin's titles in the bar. The window's shape is fixed for
the same reason — a plugin says what goes in it and NanoTorrent decides how it
looks, so no script can draw something that passes for the client asking for a
password. Widening that later is easy; narrowing it once plugins depend on it
is not.

`network` is also the permission that changes what the others mean. Held with
`read`, it turns "see your torrents" into "tell anyone about your torrents",
and nothing in the host can tell a feed request from an upload of your torrent
list. That is why approval is asked for the whole declared set at once rather
than a line at a time — the combination is the decision, not the parts.

Plugin settings now apply on Ok, like every other tab. The host stops what it
was running, drops what it drew, and loads whatever the settings say; a script
edited on disk is picked up the same way. It is a clean restart of the plugin
rather than a patch applied to a running one, so a reloaded plugin loses its
top-level scope — which is what a restart would have done to it anyway, and is
far easier to reason about than keeping some plugins alive across the change.

Two smaller additions round it out: an `on_tick` handler, once a minute on a
wall-clock deadline so a busy session cannot starve it, and `parse_json` /
`parse_xml`, which need no permission because they are arithmetic on a string
the script already holds. Without the latter, writing a feed reader would have
meant writing an XML parser in Rhai.

The proof is a second shipped example: **`rss.rhai`**, a working feed reader
built from exactly those pieces — feeds in the upper list, the selected feed's
items below, click one to download it. Examples are now seeded per example
rather than only into a folder that does not exist yet, so upgrading to 0.3.2
delivers it to profiles that already have a plugins folder, while an example
you delete stays deleted. It is covered by a test that runs the shipped script
against a real HTTP server on a loopback port, through the real parser and the
real store, so what is tested is the plugin people actually get rather than a
sketch of it.

Three things this shook out. Rhai halves several of its own limits under
`debug_assertions`, so a plugin could compile in a release build and fail to
parse in a debug one; every limit is now set explicitly rather than inherited.
`Configuration::set` is an UPDATE against a row a migration created, which
silently drops a key that has none — plugin names cannot be known at migration
time, so the plugin store uses `persistent_object` instead. And the string
ceiling was 64 KB while `http_get` was allowed to fetch 4 MB, which meant every
feed over 64 KB was fetched successfully and then refused by the engine. Those
two are one number now, because they were never independent: the body comes
back *as* a string, and a limit the plugin author cannot see, cannot raise and
did nothing to earn is not a limit, it is a bug.

That last one is also why a handler that fails now says so in the plugin's own
window rather than only in the log. A window stuck on "Checking…" with a
healthy log file somewhere else is indistinguishable from a hang, and the
status line is where somebody is already looking.

Away from plugins, the toolbar gained **two live speed charts**, one per
direction, each showing the last minute. They ride the refresh tick the list
already runs on, so sixty samples is a minute exactly and they cost no timer of
their own.

Two decisions worth recording. They are *not* drawn to a common scale: each
fills its own height at its own peak, because on a client that is mostly
downloading a shared scale flattens upload into a line along the bottom and
shows nothing at all. The price is that the two cannot be compared with each
other by height, so each states its own peak in its tooltip and wears its own
label. And however few samples exist they are spread across the whole width
rather than each taking a fixed slice, so the charts are not mostly empty
during the first minute - which is exactly when someone has just opened the app
and is looking at them. The cost there is that a sample slides leftward until
the buffer fills, so the time axis only settles after a minute.

Each is resizable on its own and remembers its width, with a double-click to
put it back.

**v0.3.1** adds the **plugin host**: optional [Rhai](https://rhai.rs) scripts
that react to torrent lifecycle events and drive the session back. It was
written before 0.2.1 and parked untracked ever since; what took it this long
was not the host but deciding what a script should be allowed to do.

The answer is a **permission model**. Every plugin declares what it may reach
on one line — `//! permissions: read, control, notify` — which NanoTorrent
reads from the source text *without running the script*, because the point is
knowing what it wants before any of it executes. Seven permissions, coarse on
purpose: "remove torrents and delete their files" is a decision someone can
make, and a list of sixteen function names is not. Enforcement is by
construction rather than by checking — each plugin gets its own engine holding
only what it was granted, so reaching past the grant fails with "function not
found" and there is no way to probe for what sits behind a permission you do
not hold. Consent is stored as the *set* asked for, so a script edited to want
more is held until the new set is approved; an updated plugin cannot quietly
widen its own reach. A script asking for nothing needs no approval at all, since
it can only write to the log, and prompting for that would train people to click
through the prompts that matter.

**Preferences ▸ Plugins** lists what is installed, what each one wants in plain
language, and switches them on and off individually. A plugin that fails to
compile stays *ticked* and shows the error with its line and column - that it is
broken is a fact about the script, not a setting to undo on someone's behalf.
An example plugin is written to the folder on first run, switched off.

Plugins are distributed as source: Rhai has no serialised-AST or bytecode
format, which suits a design whose permission header is only trustworthy
because it is read from the same text that will run.

0.3.1 also finishes the **notifications** story. A finished download raised a
real toast on Windows and nothing at all on Linux or macOS, which made the
Preferences switch a lie on two platforms out of three; both now get a native
notification through the same one-line entry point. Linux needs a D-Bus
notification daemon, and macOS needs to be told which bundle to attribute the
notification to or it would show as Terminal's.

And the **update prompt now knows which install it is talking to**. A
Microsoft Store copy used to be pointed at the GitHub release page, where
running the installer does not upgrade the packaged app - it cannot see it -
but installs a second NanoTorrent beside it, with its own settings and its own
Start menu entry. Windows tells a packaged process its own package family name,
so a Store build is sent to its own Store page instead. The NSIS installer asks
before installing over a Store copy, for anyone who arrives from the website by
hand.

Three smaller things, all of them cases of the program knowing something and
not saying it. **A failure to start is now reported** - always on stderr, and
on Windows in a message box too unless it was launched from a terminal, where
stderr is already being read and a modal box would just block a script. That
includes a second copy that cannot hand its arguments to the first, which used
to exit without a word. **A second launch raises the running window** even with
nothing to forward, where before it silently did nothing and looked like a
failure to open. And the Trackers tab **stopped calling LSD "Not supported"**:
that string was hardcoded back when the engine underneath genuinely had no
local service discovery, and librqbit 9 has it - the row now reports whatever
Preferences ▸ Connection says, the way the PeX row beside it already did.

The web interface also had its buttons, dropdowns and text fields put on one
shared height, which they had drifted off in ones and twos.

**v0.3.0** is the **BitTorrent v2** release. The engine underneath it moved from
librqbit 8.1.1 to 9.0.1 to get there, and the patch set was re-cut against the
new sources rather than forward-ported.

**v2-only `.torrent` files and v2-only magnets both download and seed**, and
hybrids announce in both swarms at once. No librqbit release implements BEP 52
([rqbit#546](https://github.com/ikatson/rqbit/issues/546)) — 9.0.1 ships an
`Id32`, an `ISha256` trait and seventeen BEP 52 error variants, none of which
anything constructs — so `src/bittorrent/v2.rs` implements it here, on seams
patched into the engine rather than in a fork. A v2 torrent identifies its
pieces by a merkle tree of SHA-256 over 16 KiB blocks instead of a flat list of
SHA-1 hashes, so verification re-derives each piece's root and compares it with
the `pieces root` in the file tree. A magnet is the harder half: `piece layers`
live in the *torrent file*, not the info dict, so they exist nowhere in what BEP
9 hands you. They are fetched from the peer with the v2 hash messages (21, 22
and 23), each answer checked against the file's `pieces root` before a single
byte of content is requested. Verified against libtorrent's own v2 test swarm —
all ten piece layers fetched and checked in 83 ms, then 1.43 GiB of a 1.45 GiB
torrent downloaded and hash-verified.

The patches were consolidated at the same time, and again since: **15 numbered
features across 20 files and four vendored crates**, one number per feature,
applied in order and round-tripping clean — the whole stack reverses back to
the pristine crates.io sources, which is what keeps a re-vendor honest. `vendor/librqbit/PATCHES.md` documents each one, what it
seams open, and which of the old patches librqbit 9 made redundant.

Four more BEPs came with it. **Fast extension** (BEP 6) speaks all five
messages, so `have all` / `have none` replace a whole bitfield and a declined
request is answered with `reject request` instead of a dropped connection.
**WebSeed** (BEP 19) reads `url-list` and turns each seed into a synthetic peer
fed by HTTP range requests, so its pieces are hash-checked like any other — a
live test against a 100 MiB file taught it two things a unit test could not, that
a request must cover a whole piece rather than each 16 KiB chunk (6400 requests
for one file, otherwise) and that a failed fetch has to retry rather than kill
the seed, since with one web seed configured "someone else will have it" is
false. **`upload_only`** (BEP 21) is set when we arrive already complete, and two
upload-only ends now hang up instead of holding a connection with nothing to
trade. **Padding files** (BEP 47) are recognised and hidden — they are alignment,
not content, and nothing is downloaded for one either way. Existing profiles
will see file lists get shorter; Preferences ▸ General puts them back.

**uTP** (BEP 29) and **local service discovery** (BEP 14) come from librqbit 9
and are both exposed in Preferences ▸ Connection. LSD is **on** by default, so
an upgraded profile starts announcing on the local network; uTP is **off**,
because it adds a UDP socket on the same port and upstream still calls it
experimental.

One bug found along the way was worth the whole exercise: **the DHT had been
dead on Windows**, failing 24 ms after start with `ConnectionReset`. Windows
reports an ICMP port-unreachable by failing the *next* `recv_from` on a
connectionless UDP socket, which is not a thing Unix does, so code written on
Unix treats it as fatal and stops — and there is always one dead bootstrap node.
Switching `SIO_UDP_CONNRESET` off moved the failure to `WSAENETRESET`, which
needed `SIO_UDP_NETRESET` too. Both are now cleared on every UDP socket the
engine opens, which fixes the DHT, uTP and LSD together.

Finally, the Linux build stopped being a claim: a full run on Ubuntu 24.04 built
both binaries warning-free, passed the suite, exercised the XDG profile path,
the desktop entry and the web interface end to end, and downloaded a 123 MB
torrent from real peers through the GUI.

**v0.2.5** adds a **toolbar** above the torrent list - add magnet, add torrent,
remove, start, stop and Preferences as coloured icon buttons, with the
selection-dependent three disabled until something is selected - and gives the
details panel a tab bar of its own. The built-in TabWidget stretched its tabs
across the full width and had nowhere to put an icon; the replacement sizes each
tab to its content and puts a glyph in front of the label.

It also gives the web interface a **Preferences drawer** - the hamburger at
the top right slides in a panel with every setting the desktop dialog has, in the
same five groups, and **in the configured language** - the page's own strings
are substituted server-side from the same `lang/*.json` the desktop uses, so
there is no flash of English and no second request. The language picker lists
endonyms, like the desktop one. It is generated from the command line's own registry,
so all three surfaces share one list, one set of types and one validator: a
setting added there appears in the drawer with the right control and the right
range, and a rejected value comes back with the same message `--set` would print.
Edits are collected rather than written as you go: **Save changes** writes them,
asks the session to pick them up (the same rebuild Preferences ▸ OK performs, so
rate limits, DHT, PeX, encryption and the proxy take effect at once) and reloads
the page. `web-*` changes are the exception - they are stored but not applied to
the running server, since restarting the interface out from under the request
that changed it would answer with a dropped connection.

It also adds **Set location**, the counterpart to Move storage: Move
relocates the *files*, Set location relocates the *torrent*, for data you moved
by hand, onto another drive, or restored from a backup somewhere else. Re-adding
at the new folder makes the engine verify what is there, so an intact copy comes
straight back as complete and a partial one keeps whatever checks out. Nothing is
deleted either way, and pointing it somewhere with no data warns rather than
quietly starting an 18 GB re-download.

The folder it wants is the one that *directly contains* the files. An explicit
output folder is used verbatim by the engine, and a multi-file torrent's paths
exclude its own directory (BEP 3 keeps that in `info.name`), so naming the parent
finds nothing, creates empty files and downloads the lot again - the likeliest
reading of "changed the path and everything started downloading". Set location
now tries `<chosen>/<torrent name>` before giving up, which is where the data
actually is when it came from a client that does create that folder. Also on the
web interface, as a **Location** button and `POST /api/torrents/{hash}/location`.

The README gained a **BEP support table**, checked against the vendored engine
rather than against the settings database - which is how it records that the
`lsd` preference round-trips but BEP 14 is not implemented.

Two things that were wrong are fixed. Starting the app fired a **burst of
"download complete" notifications** for torrents that were already finished: a
restored torrent reports unfinished while the engine verifies it and flips to
finished a tick or two later, which the completion watcher could not tell from a
real download. It now suppresses exactly one completion per torrent that already
had a recorded finish, so a later recheck still announces properly. And the
**taskbar icon** went generic after 0.2.4 renamed the executable — the Start
Menu shortcut that carries the AppUserModelID, which is what Windows resolves the
icon through, was only ever written once and still pointed at the old path. It is
now rewritten whenever the target moves.


**v0.2.4** finishes the translations - all 41 languages are complete, where
before only English covered the whole UI - and fixes two things that were
quietly wrong. The Progress column rounded up, so a torrent one piece short of
done showed a full bar over a Downloading status; it now floors, and reads
100% only when it is. And the engine's record of which pieces it had verified
was only written every 16 MB and never when pausing, so an unclean exit could
lose it: the data was still on disk, but the torrent came back a few pieces
short with a file that played almost to the end. It is now flushed on pause
(vendored patch 0007).

The details panel labels its info hash by what the torrent actually carries -
a hybrid shows both v1 and v2 - and the divider between its two columns can be
dragged. The View menu ticks the panels that are showing. A torrent that
cannot be added now says so in a red toast instead of only reaching the log.
BitTorrent v2-only torrents are read and downloaded rather than refused, and a
v2-only *magnet* — which cannot work yet — says why instead of failing with the
engine's "didn't contain a BTv1 infohash".

Lists gained the sizing behaviour they were missing. Columns can be dragged,
double-clicked to fit one column, or reset from a right-click menu, in the
torrent list and in all three details tabs - which previously had fixed widths
and no way to see a long file name. Widths are remembered per list, in the
`column_state` table PicoTorrent has carried since 2018 and NanoTorrent had
migrated but never read. The details panel's height and its divider are
remembered too, and the Overview's divider now sizes its right half to fit the
info hashes rather than cutting them in half. The Add torrent(s) dialog got a
divider of its own, so a batch of long file names is readable without guessing
at elided text.

The web interface gained an Advanced section for the HTTP server's own tuning
(timeouts, keep-alive, connection limits, worker threads, request size), every
value clamped so nothing typed there can stop it starting. Repeated failed
logins from one address are now refused with a 429 rather than being allowed
to continue forever, and Preferences keeps its dialog open, with the reason,
when the interface declines to start - previously the error was written to a
window that closed on top of it.

**v0.2.3** is a Linux release. Opening a torrent's download folder opened the
parent directory and said nothing when it failed; the window icon fell back to
a generic one on Wayland, because the app id was set before the UI backend
existed and the call quietly did nothing; and the notification-area icon never
appeared in a sandbox, because the tray implementation could not own the bus
name it claims there. Adds a `tools/set-version.ps1` that sets the version
everywhere it is written down.

**v0.2.2** fixed a startup crash: switching off the notification-area icon
left the app unable to launch, and the setting could not be reached to undo it.
The "Skip 'Add torrent' dialog" preference also works now, having been stored
and never read.

**v0.2.1** added batch torrent adding to both UIs, the low-disk guard, and
gave the client its own name in the BEP 10 handshake — until then peers saw
`rqbit` rather than NanoTorrent. It also fixed a bug that could leave the app
unable to start: the session index was renamed into place without being
flushed first, so a full disk or a crash could replace it with an empty file.
It is now fsynced before the rename, and an unreadable index is moved aside
rather than being fatal.

**v0.2.0** replaced the Win32 front end (native-windows-gui) with Slint,
bringing Linux and macOS support, and added the web interface, live language
switching and the labels/filters management UI. The original UI is in the
history up to that tag.

## A note on the translations

**Every language other than English is machine-assisted.** The 75 non-English
locales in `lang/`, and the `--help` text they render, started as PicoTorrent's
original files, which stopped well short of covering this port; the rest was
filled in by an AI during development rather than by a native speaker. English
(`en-US`) is the source and the only one written by hand. Any inherited string
still naming the old product is renamed on load — except the credit in About,
which is meant to say PicoTorrent.

Expect the usual failure modes: wording that is grammatical but not what a
person would say, an inconsistent choice between two valid terms, and technical
strings — "TLS handshakes in flight", "grace period on shutdown" — that read
more literally than they should. Nothing here is a placeholder or an empty
stub; the files are complete and carry an identical key set, and the risk is
quality rather than coverage.

**Corrections are welcome, and they are the point of this section.** The
failure mode is a wrong word in a language none of us reads, not a missing one,
so a report from someone who reads it is worth more than any amount of
re-checking from this end. The easiest way to send one is a
[GitHub issue](https://github.com/Power2All/nanotorrent/issues) — the locale,
the key or the English text, and what it should say. Fixes are also cheap to
test: each locale is a flat `lang/<code>.json`, and a `lang/` folder placed
next to the executable overrides the compiled-in copy per locale, so a
correction can be tried without rebuilding. See also
[AI-DECLARATION.md](AI-DECLARATION.md), which covers the rest of the project.
