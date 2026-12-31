# Plugins

NanoTorrent runs plugins written in [Rhai](https://rhai.rs) — a small, pure-Rust
scripting language — or in [Lua](https://www.lua.org) 5.4. A plugin is one
`.rhai` or `.lua` file that defines handler functions; NanoTorrent calls them
when things happen to your torrents.

The two languages are equals. Every function below exists in both, takes the
same arguments, answers the same way, and is gated by the same permission —
they are written once and handed to each language. Pick the one you would
rather write; [Lua plugins](#lua-plugins) covers what reads differently.

A worked example ships with NanoTorrent: the first time it runs it writes
[`example.rhai`](plugins/example.rhai) into your plugins folder, **switched
off**, so there is something to read before there is something running.

## Enabling

Two switches, both off by default.

1. **The host.** `nanotorrent --plugins on`, or Preferences ▸ Plugins ▸
   *Enable plugins*. Nothing runs until this is on.
2. **Each plugin.** Preferences ▸ Plugins lists every `.rhai` and `.lua` file found and
   turns them on and off individually. A plugin switched off is never compiled
   or run at all.

Both take effect immediately. Pressing Ok, or approving a plugin, stops what
was running and loads whatever the settings now say - there is no restart, in
keeping with the rest of Preferences. A reloaded plugin starts fresh: it loses
whatever it was keeping in its top-level scope, exactly as a restart would have
made it. Anything it must keep belongs in `data_set`.

NanoTorrent places its own examples in that folder — `example.rhai`,
`rss.rhai`, `player.rhai` and, in Lua, [`diskguard.lua`](plugins/diskguard.lua)
and the search engine [`search.lua`](plugins/search.lua) (see
[below](#the-shipped-search-engine)), each with its `_translations.json` —
switched off and unapproved. Each is offered
once, by name, so a new example added in a later version reaches a profile that
already has the folder, and one you delete stays deleted. One that is there
already is never overwritten - you may have changed it - but when NanoTorrent
carries a newer `version:` of it, its row in Preferences (and in the web
interface's plugin list) says so, with an *Install* button.

`player.rhai` is the one to read before approving: it asks for `execute`, and
arriving in the folder is not consent to anything. Nothing in it runs until you
tick it and approve that list yourself.

Drop your own `.rhai` or `.lua` files in beside them:

| Platform | Folder |
|---|---|
| Windows | `%LOCALAPPDATA%\NanoTorrent\plugins` |
| Linux | `~/.local/share/nanotorrent/plugins` (or `$XDG_DATA_HOME`) |
| macOS | `~/Library/Application Support/NanoTorrent/plugins` |

In portable mode (`NANOTORRENT_PORTABLE`, or a `portable.txt` next to the
executable) it is a `plugins` folder beside the executable instead. Preferences
▸ Plugins ▸ *Open plugins folder* opens the right one.

A file added, edited or deleted while NanoTorrent is running is picked up the
next time the plugin settings are applied - press Ok in Preferences ▸ Plugins
and the folder is read again.

Plugins work headless too — a headless build, or `--headless` — and that is
arguably where they are most useful, since there is no window to watch. There
is no Preferences dialog there, so use `--plugins on` and, for now, approve
permissions from the window: start once without `--headless`, or use a
desktop build sharing the same profile.

## Permissions

Every plugin declares what it may reach, on one line, before any of it runs:

```rhai
//! permissions: read, control, notify
```

or, in Lua:

```lua
-- permissions: read, control, notify
```

NanoTorrent reads that line **from the source text, without executing the
script** — the whole point is knowing what a script wants before any of it
runs. Only the leading comment block is scanned, so a `permissions:` line
further down, or inside a string, cannot quietly widen the request.

| Permission | Grants |
|---|---|
| `read` | `torrents`, `torrent`, `exists`, `files`, `peers`, `trackers`, `share_limits`, `magnet_uri`, `stream_url`, `dht_nodes`, `listen_port`, `session_rates`, `labels`, `free_space`, `piece_map`, `speed_limits` |
| `control` | `pause`, `resume`, `recheck`, `reannounce`, `queue_move`, `set_file_priority`, `set_share_limits`, `rename` |
| `add` | `add_magnet`, `add_torrent_file`; and being asked first about every add, with `on_torrent_adding` |
| `labels` | `set_label`, `clear_label`, `create_label`, `delete_label` |
| `storage` | `move_storage`, `set_location`, `rename_folder` |
| `remove` | `remove` — **including deleting the downloaded files** |
| `notify` | `notify` |
| `network` | `http_get`, `http_request`, `resolve_magnet`; `add_torrent_url` together with `add`; tracker editing together with `control` |
| `data` | `data_get`, `data_set`, `data_remove`, `data_keys` |
| `ui` | `ui_window`, `ui_rows`, `ui_groups`, `ui_buttons`, `ui_input`, `ui_status`, `ui_form`, `ui_form_close`, `ui_menu`, `ui_file_menu`, `ui_torrent_menu`, `ui_status_bar`, `ui_details_tab`, `ui_details`, `ui_column`, `ui_column_values`, `ui_configurable`, `ui_show` |
| `speed` | `set_speed_limits`, `set_alt_speed_limits`, `set_alt_speed` |
| `search` | `search_engine`, `search_engines`, `search_results` — a search engine in the Search window; fetching a site also needs `network` |
| `execute` | `run`, `open` — **start programs on this computer, as you** |

A folder is reach over the machine too: `add` with a `save_path`, and the
`storage` moves, decide where a torrent's files go, and the torrent decides
what they are called. So there are places no torrent's files go, whoever
picked the folder — a plugin, the web interface or you: NanoTorrent's
plugins, session and language folders; any file directly in its profile
folder or beside the program; the hidden entries of your home folder
(`.config`, `.local`, `.ssh`, `.bashrc`, …) and `~/bin`; `~/Library` on
macOS; and `%APPDATA%`, `%LOCALAPPDATA%` and the PowerShell profile folders
on Windows. The temporary and cache folders are allowed, unless one is set to
the home folder or above it. A torrent aimed at one of those fails to add or to move, and
says which folder it was. Everywhere else your account can write still
takes them, so `add` and `storage` are still worth reading the plugin for.

`network` is the one that changes what the others mean. A plugin holding
`read` and `network` together can send everything it can see to anyone, and
nothing in the host can tell a feed request from an upload of your torrent
list. That is why the approval prompt shows the whole set at once rather than
asking one line at a time — the combination is the decision, not the parts.

`execute` is the largest thing on the list and reads last in the prompt for
that reason. A plugin holding it is limited by what your account can do and by
nothing else: the other twelve permissions describe reach over *torrents*, and
this one describes reach over the *machine*. There is no sandbox behind it, no
allow-list of programs, and no way for the host to tell a media player from
anything else. Grant it to scripts you have read, and read what changed when
one updates — which the host makes you do, because a plugin that adds
`execute` to its header is held until you approve the new set.

What the host does offer is a record. Every `run` and every `open` is written
to the log at `INFO` with the plugin's name, the program and its arguments,
before the process starts. Nothing is shelled out: the program and each
argument are passed separately, so a filename out of a torrent cannot become a
second command however it is spelled.

`log`, `t`, `now`, `os`, `tick_every`, `ui_icon` and the parsing and
`regex_*` helpers need no permission. A script that declares nothing gets
those and nothing else, and needs no approval — there is nothing to consent to.

### How it is enforced

Each plugin gets **its own Rhai engine or Lua state**, holding only the
functions it was granted. A function you did not ask for is not registered, so
calling it fails — *"function not found"* in Rhai, *"attempt to call a nil
value"* in Lua — rather than being refused at runtime. There is no
way to probe for what sits behind a permission you do not hold, and no shared
engine that could leak one plugin's grant to another.

Ask for the least you need. Over-asking is not free: it is shown to the user in
plain language before they approve, next to your plugin's name.

### Approval, and what invalidates it

A plugin asking for anything is **held** — discovered, listed, but not loaded —
until the user approves it in Preferences ▸ Plugins. The log says so:

```
WARN plugin tidy-up is waiting for approval of: read, storage, remove
```

*Approve* grants the set the row showed you, and only if the file still asks
for exactly that: one changed since the list was drawn — edited, or updated
from the web interface — is shown again with its new set instead.

Consent is stored as **the set you asked for**, not a yes/no flag. Edit the
header to want more and the stored grant no longer matches, so the plugin is
held again until the new set is approved. This is deliberate: an updated plugin
cannot quietly widen its own reach. Editing it to ask for *less* also
re-prompts, which is the harmless direction.

An unknown word in the header is reported rather than ignored, because a typo
silently dropping a permission looks like the host is broken.

## Handlers

Define any of these. All are optional; a plugin that defines none does nothing.

| Handler | Called when |
|---|---|
| `on_session_start()` | The plugin host has finished loading |
| `on_session_stop()` | Shutting down — best effort, see below |
| `on_torrent_added(hash, name)` | A torrent appears in the session |
| `on_torrent_completed(hash, name)` | A torrent finishes downloading |
| `on_torrent_removed(hash, name)` | A torrent leaves the session |
| `on_torrent_duplicate(hash, name)` | Something already in the session was added again |
| `on_torrent_state(hash, name, old, new)` | A torrent's `state` changed — see below |
| `on_error(message)` | Background work failed |
| `on_tick()` | Once a minute, or as often as `tick_every` asked |
| `on_ui_open()` | Your window appeared on screen |
| `on_ui_row(id)` | A row in your window's main list was clicked |
| `on_ui_group(id)` | A row in the upper list was clicked |
| `on_ui_button(id, input)` | A button was pressed; `input` is the text field |
| `on_ui_menu(id)` | An item in your menu-bar dropdown was chosen |
| `on_file_menu(id, hash, index, name)` | One of your items was used on a file |
| `on_torrent_menu(id, hashes)` | One of your items was used on torrents in the list; `hashes` is every one selected |
| `on_details(hash)` | The details panel's Plugins tab is showing this torrent — answer with `ui_details` |
| `on_torrent_adding(info)` | A torrent is about to be added — its answer decides; needs `add`, see [Deciding about an add](#deciding-about-an-add) |
| `on_ui_form_configure(form_id, field_id, values)` | The gear after a `check` field with `configure = true` — see [Forms](#forms) |
| `on_search(query, category)` | Someone searched — see [Search engines](#search-engines) |
| `on_search_download(link)` | One of your results was chosen; optional |
| `on_ui_form(form_id, values)` | A form was saved; `values` is field id to value |
| `on_ui_form_cancel(form_id)` | A form was dismissed without saving |
| `on_ui_configure()` | Configure was pressed on your Preferences row |

The torrent handlers - `on_torrent_added`, `_completed`, `_removed`,
`_duplicate`, `_state` - and `on_error` are only called on a plugin with the
`read` permission: they tell it which torrents you have, and that is what
`read` asks you to allow.

`on_tick` fires on a wall-clock deadline, so a busy session does not starve it.
Once a minute unless the plugin calls `tick_every(seconds)` — from its top
level or any handler — which sets that plugin's own interval, anywhere from 5
seconds to a day. Each plugin has its own timer, so one that ticks every five
seconds does not make the others tick faster. Nothing else fires it, so a plugin
that wants to poll something should do it here rather than in a loop.

`on_torrent_state` hands over the old and new values of a torrent's `state`
field (`Downloading`, `DownloadingPaused`, `Uploading`, `UploadingPaused`,
`DownloadingQueued`, `UploadingQueued`, `CheckingFiles`, `DownloadingMetadata`,
`Error`). The two queued states are a torrent the queue limits paused, which
the queue starts again by itself; paused is the user's. The session has no event for
that, so the host compares states every five seconds — **only** while some
plugin defines the handler; nobody listening costs nothing. A torrent new since
the last look was announced by `on_torrent_added` and has no old state to
report, and the first look after a (re)load only records.

`on_torrent_duplicate` is a re-add of something the session already holds — a
magnet clicked twice, a feed that republished an item. It is its own event
rather than a second `on_torrent_added`, which would have a plugin count the
same torrent twice.

Lifecycle events are detected by the session itself, not by the UI, so they
fire the same way whether you added the torrent from the window, the web
interface, a magnet link handed to a second instance, or another plugin.

`on_session_stop` is best effort: NanoTorrent does not wait for the plugin
thread before exiting, so a slow handler may be cut off mid-run. Do not use it
to save anything you cannot lose — write state out as you go instead.

`on_torrent_completed` fires on a genuine transition. Torrents that were already
complete when NanoTorrent started do not fire it, and a recheck that un-finishes
a torrent lets it fire again when it re-completes.

`on_file_menu` is told which item was used *and* which file it was used on, so
a plugin needs nothing remembered between drawing the menu and the click
arriving. It fires the same way from the desktop details panel and from the web
interface — a plugin cannot tell the two apart, and should not try.

## Keeping state between events

Top-level statements run once, when the plugin loads, and the variables they
create are visible to your handlers — and mutable from them:

```rhai
let seen = 0;

fn on_torrent_completed(hash, name) {
    seen += 1;                       // persists across calls
    log("that is " + seen + " this run");
}
```

The scope belongs to that one plugin. Another plugin's top-level `seen` is a
different variable, and neither can see the other's.

**Only handlers can see it.** Rhai functions are pure: the scope is given to
the function NanoTorrent calls, and not to anything that function calls in
turn. This is the single thing most likely to catch you out when a plugin grows
past one handler:

```rhai
let items = [];

fn draw() { ui_rows(items); }        // WRONG - "variable not found: items"
fn draw(list) { ui_rows(list); }     // right - pass it down

fn on_ui_open() {
    items = fetch();                 // fine, a handler sees the scope
    draw(items);
}
```

Keep state in the handlers and pass it to helpers as arguments.

### Across restarts — needs `data`

The scope is gone at restart. For anything that has to outlive the session:

| Function | Effect |
|---|---|
| `data_get(key)` | The stored string, or `()` if there is none |
| `data_set(key, value)` | `false` if the store is full — check it |
| `data_remove(key)` | Forget one key |
| `data_keys()` | Every key this plugin has stored |

Strings only, and namespaced by plugin, so one plugin cannot read or overwrite
another's. There is a 64 KB ceiling per plugin: it lives in the settings
database, which is not the place for a cache of every item a feed ever
published. `data_set` returning `false` means you are over it — prune and
retry rather than ignoring the result.

## What a plugin can call

**Reading** — needs `read`

| Function | Returns |
|---|---|
| `torrents()` | Array of maps, one per torrent |
| `torrent(hash)` | One map, or `()` if it is gone |
| `exists(hash)` | `bool` |
| `session_rates()` | `#{ download: int, upload: int }`, bytes/sec |
| `files(hash)` | Array of `#{ index, name, length, progress, priority }` |
| `peers(hash)` | Array of `#{ addr, state, fetched_bytes, pieces, uploaded_bytes, connection, client, progress }` - `connection` is `"tcp"`, `"utp"` or `"socks"`, `client` what the peer calls itself, both empty until known; `progress` how much of the torrent the peer has, 0 to 1 |
| `trackers(hash)` | Array of `#{ url, tier }` |
| `share_limits(hash)` | `#{ ratio, seed_minutes }` — `()` where there is no override |
| `magnet_uri(hash)` | A magnet link for a torrent already added, or `""` |
| `dht_nodes()` | Routing table size, `0` when DHT is off |
| `listen_port()` | The port peers are told to reach, `0` if not listening |
| `stream_url(hash, index)` | A URL a media player can open for one file, or `""` |
| `labels()` | Array of `#{ id, name }` — every label there is |
| `free_space(hash)` | Free bytes on the disk the torrent saves to, or `()` if that cannot be told |
| `piece_map(hash, columns)` | `#{ have, inflight }`: `columns` numbers 0–255 each, as the details bar draws it (1–4096 columns) |
| `speed_limits()` | `#{ download, upload, alt_download, alt_upload, alt_speed, alt_active }`, KB/s, `0` is unlimited |

`trackers()` gives URLs and tiers, not the Trackers tab's status column: that
column is translated, and a plugin branching on it would work in English and
quietly stop working in the other 75 languages.

`stream_url` is how a plugin hands a file to something that is not NanoTorrent.
It points at `127.0.0.1` and carries a **capability token**, not your password:
the token is good for that one file of that one torrent, dies half an hour
after its last use, and is never written to disk. A plugin cannot read the web
interface's password and does not need to. The URL serves byte ranges out of a
file that is still downloading, so a player can start before the torrent
finishes.

It returns `""` when the web interface is switched off, because then there is
nothing listening to stream from — check for that rather than handing a player
a URL into a closed port.

`free_space` answering `()` means *do not know*, not *full*: a plugin that
pauses everything because a disk could not be asked is worse than the disk
filling. `speed_limits` reports what is in force; `alt_speed` is the manual
switch and `alt_active` whether the alternative limits apply right now, which
the schedule can also make true.

Each torrent map has: `hash`, `name`, `save_path`, `label`, `progress` (0.0–1.0),
`ratio`, `paused`, `error`, `size`, `remaining`, `downloaded`, `uploaded`,
`download_rate`, `upload_rate`, `peers`, `seeds`, `queue_position`, `state`.

Field names match the web API's JSON, so a plugin and a web client describe the
same torrent the same way.

**Acting**

| Function | Effect | Needs |
|---|---|---|
| `pause(hash)` / `resume(hash)` | Pause or resume | `control` |
| `recheck(hash)` | Force a recheck | `control` |
| `reannounce(hash)` | Announce to the trackers now | `control` |
| `queue_move(hash, where)` | `"top"`, `"up"`, `"down"`, `"bottom"`; `false` for anything else | `control` |
| `set_file_priority(hash, index, priority)` | 0 skips the file, 1 is normal, higher is sooner | `control` |
| `set_share_limits(hash, ratio, minutes)` | Either may be `()` to clear that half | `control` |
| `rename(hash, name)` | The name shown in the list; nothing on disk changes | `control` |
| `rename_folder(hash, name)` | `bool` — renames the torrent's folder on disk; `false` (with the reason in the log) for a single-file torrent or a taken name | `storage` |
| `set_location(hash, folder)` | Where it will live, without moving what is there | `storage` |
| `add_tracker(hash, url, tier)` | `bool` — the URL is validated as in the UI | `control` **and** `network` |
| `edit_tracker(hash, from, to)` | `bool` | `control` **and** `network` |
| `remove_tracker(hash, url)` | | `control` **and** `network` |
| `add_torrent_file(base64)` / `(base64, save_path)` | `bool` — a `.torrent` the plugin already has | `add` |
| `remove(hash)` | Remove, keeping files | `remove` |
| `remove(hash, delete_files)` | Remove, optionally deleting files | `remove` |
| `move_storage(hash, folder)` | Move the download | `storage` |
| `set_label(hash, id)` / `clear_label(hash)` | Labels | `labels` |
| `create_label(name)` | The label's id — an existing label of that name is returned, not duplicated | `labels` |
| `delete_label(id)` | Delete it, clearing it from every torrent that has it | `labels` |
| `set_speed_limits(down, up)` | The global limits, KB/s, `0` for unlimited | `speed` |
| `set_alt_speed_limits(down, up)` | The alternative ("turtle") limits, KB/s | `speed` |
| `set_alt_speed(on)` | The turtle switch | `speed` |
| `add_magnet(uri)` / `add_magnet(uri, save_path)` | Add a magnet link | `add` |
| `notify(title, body)` | Desktop notification | `notify` |
| `log(message)` | Write to the NanoTorrent log | — |

Tracker editing needs **both** `control` and `network`, which no other call
does. Adding a tracker is a control operation on a torrent, but its consequence
is disclosure: the torrent starts announcing to a server the plugin chose, which
is your address and what you are downloading going somewhere new. A plugin
holding only `control` can stop and start a torrent; it cannot redirect where
that torrent tells the world about itself.

`speed` is the one permission that writes a setting, and only these: the
transfer limits the turtle button and the Speed tab already let anyone at the
keyboard change. Rates are clamped to 0–10,000,000 KB/s and take effect within
a second. A plugin can slow things down at night or when a game starts; it
cannot touch anything else in Preferences.

`add_torrent_file` is the other half of `http_get`. `add_torrent_url` fetches
for you, which is no use when the file is behind a header, a cookie or a POST —
fetch it yourself, then hand over the bytes.

**Reaching the network** — needs `network`

| Function | Returns | Needs |
|---|---|---|
| `http_get(url)` | `#{ ok, status, body, error }` | `network` |
| `http_request(#{ url, method, headers, body })` | `#{ ok, status, body, error, headers }` | `network` |
| `resolve_magnet(uri)` | `#{ name, size, files: [#{ index, path, size }] }`, or `()` | `network` |
| `add_torrent_url(url)` | `bool` — fetches and adds it | `network` + `add` |
| `add_torrent_url(url, save_path)` | The same, into a folder | `network` + `add` |
| `add_torrent_url(url, #{ save_path, label, paused })` | The same, with options | `network` + `add` |

Only `http` and `https`; `file://` is refused before the request is made, so
the network permission cannot be turned into a filesystem read. A response is
capped at 4 MB and 30 seconds. An unreachable server is not an error that kills
your handler — it comes back as `ok: false` with `error` set, because a plugin
polling the internet on a timer will meet one sooner or later.

`http_request` is `http_get` with the rest of HTTP: a `method` (`GET`, the
default, `POST`, `PUT`, `PATCH`, `DELETE` or `HEAD`), `headers` as a map of
name and value, and a text `body`. It is for an API that wants its token in a
header, a login that is a POST, or a site that turns away a client with no
`User-Agent`. The answer has the response's `headers` too, names in lower case;
a header sent more than once (`set-cookie`, usually) has its values on separate
lines. A mistake in the request — no `url`, an unknown method, a header name
HTTP cannot carry — is an error naming it; a server that cannot be reached is
`ok: false`, as with `http_get`, and so are the same limits.

```lua
local r = http_request({
    url = "https://api.example.org/search?q=" .. query,
    headers = { Authorization = "Bearer " .. data_get("token"), ["User-Agent"] = "NanoTorrent" },
})
if r.ok then local found = parse_json(r.body) end
```

`resolve_magnet` finds out what a magnet link is — its name, size and files —
without adding it, by fetching the metadata from the swarm the way the Add
dialog's preview does. That is why it is `network`: asking the swarm tells the
swarm. It waits at most 30 seconds, and `()` means no peer sent the metadata in
time. Like `http_get`, the wait holds up the other plugins, not the client.

`add_torrent_url` takes a magnet link as-is and fetches anything else as a
`.torrent`, which is what feeds actually contain.

The map form takes any of `save_path`, `label` and `paused`; anything you leave
out keeps its default, so a plugin that only wants to add something paused does
not have to name a folder as well. `label` is a label **name** and is looked up,
never created — a plugin should not be able to fill somebody's label list by
getting a rule wrong — so a name that does not exist means no label, and says so
in the log. `paused` is true for any non-empty value except `"0"` and `"false"`,
which is the same convention a form checkbox follows.

**Starting something else** — needs `execute`

| Function | Effect |
|---|---|
| `run(program, [args])` | Start `program` with those arguments; `true` if it started |
| `run(program)` | The same, with none |
| `open(target)` | Hand a URL, file or folder to whatever the desktop opens it with |

`run` takes the program and its arguments **separately**, and there is no shell
anywhere in the path. A space in a path needs no quoting and nothing a torrent,
a feed or a filename can say becomes a command. The child is not waited on — a
media player runs for hours — so `true` means *it started*, not *it worked*, and
a program that is not installed comes back `false` rather than raising. That is
what makes "try these four paths until one of them is VLC" the obvious way to
find a player without being able to look at the file system.

`open` names no program: the association is one the user already made. It is
how a plugin reaches "the player they chose" without being told which it is.

**Your own strings** — no permission

| Function | Returns |
|---|---|
| `t(key)` | The string for `key` in the user's language |
| `t(key, a)` | The same, with `{0}` replaced by `a` |
| `t(key, a, b)` | The same, with `{0}` and `{1}` replaced |

Put them in **`<your-plugin>_translations.json`**, beside the script — so
`player.rhai` is translated by `player_translations.json`. Locale first, key
second:

```json
{
  "en-US": { "play": "Play", "not_playable": "Nothing here can play {0}" },
  "nl-NL": { "play": "Afspelen", "not_playable": "Hier kan {0} niet mee" }
}
```

Put the **whole sentence** in the catalogue, with `{0}` and `{1}` where the
values go - do not build it with `+`. Word order is exactly what differs between
languages: `"Checking " + n + " feeds against " + m + " rules"` can only ever
come out in English order, while `"Checking {0} feeds against {1} rules"` lets
the translator put the pieces where they belong. Two placeholders is the limit;
a message with three moving parts is usually two messages.

Adding a language is one block. A key with no string in the current language
falls back to `en-US`, and then to **the key itself** — so `t("play")` on a
plugin nobody has translated yet reads `play`, which is obviously a missing
string rather than a blank control.

No permission: it is your file, beside your plugin, saying what your plugin was
going to say anyway. There is no file access here — the host reads that one
path, nothing else, and a plugin with no such file simply gets its keys back.

The language is read **when you call `t`**, not when the plugin loaded, so a
plugin's window follows somebody changing their language in Preferences without
a reload.

One thing worth copying from `player.rhai`: do not store a translated string as
a setting. It saves the option ids (`system`, `vlc`, `mpv`, `custom`) and shows
`t("player_" + id)`, so the saved value means the same thing in every language.
A dropdown whose translated label IS the stored value silently forgets itself
the day somebody switches language.

**Telling the time, and where you are** — no permission

| Function | Returns |
|---|---|
| `now()` | Seconds since the Unix epoch |
| `tick_every(seconds)` | Sets how often your `on_tick` runs (5 s to a day); returns what it was set to |
| `os()` | `"windows"`, `"macos"` or `"linux"` (the BSDs count as `"linux"`) |

A clock reveals nothing a script could not already infer from how often it is
ticked, and without one "ignore this for a week" cannot be written at all.

**Making sense of what came back** — no permission

| Function | Returns |
|---|---|
| `parse_json(text)` | Maps, arrays and scalars, or `()` if it will not parse |
| `parse_xml(text)` | `#{ tag, attrs, text, children }`, or `()` |
| `regex_match(pattern, text)` | `bool` |
| `regex_find(pattern, text)` | The first match, or `""` |
| `regex_captures(pattern, text)` | The whole match then each group, `""` for one that did not take part; `[]` for no match |

Neither needs a permission: they are arithmetic on a string you already hold.
`parse_xml` is not a full document model — no namespaces, no comments — but it
is enough to walk an RSS or Atom feed, which is the job it exists for. Entities
and CDATA are decoded, and each element's text is trimmed.

The `regex_*` functions use an engine with no backtracking, so matching time is
linear in the text whatever the pattern — `(a+)+$` simply runs. A pattern that
does not compile logs why and counts as no match. In Lua they are the safe
choice over `string.find` and friends; see [Lua plugins](#lua-plugins).

**A window of your own** — needs `ui`

| Function | Effect |
|---|---|
| `ui_window(title)` | Name the window. A plugin with no name has no window |
| `ui_input(placeholder)` | Show a text field; empty means no field |
| `ui_buttons([#{ id, label }])` | A row of buttons |
| `ui_rows([#{ id, title, subtitle, selected }])` | The main list |
| `ui_groups([#{ id, title, subtitle, selected }])` | An optional list above it |
| `ui_status(text)` | One line under the list |
| `ui_show()` | Put the window on screen now |
| `ui_menu(title, [#{ id, label }])` | Your own dropdown in the menu bar |
| `ui_file_menu([#{ id, label }])` | Your items on a file's context menu |
| `ui_torrent_menu([#{ id, label }])` | Your items on the torrent list's context menu |
| `ui_status_bar(text)` | A short line in the main window's status bar; `""` takes it away |
| `ui_details_tab(title)` | A section of yours on the details panel's Plugins tab; `""` takes it away |
| `ui_details(hash, [#{ label, value }])` | What that section says about one torrent |
| `ui_column(title)` | A column of yours in the torrent list; `""` takes it away |
| `ui_column_values(#{ hash: text })` | Each torrent's text in it, replacing the last lot |
| `ui_form(form_id, title, [#{ id, label, kind, value, options, hint }])` | A form, in place of the lists |
| `ui_form_close()` | Put the lists back |
| `ui_configurable(true)` | Ask for a Configure button in Preferences |
| `ui_icon(path)` | Your own icon, as SVG path data on a 16×16 grid — no permission needed |

Declaring a window is what lists it in the menu; `ui_show` is separate so a
plugin can prepare one at load without a window appearing unasked. Clicks come
back as `on_ui_row` and `on_ui_button`.

**Do not call `ui_show()` from `on_ui_open()`.** That handler runs *because* the
window appeared, so asking for it again from inside it is a loop. `on_ui_open`
is for filling the window; `ui_show` is for the handler that wanted it on screen
in the first place - `on_ui_configure`, or an item in your menu. `ui_show` on a
window that is already up raises it and does **not** re-run `on_ui_open`, so the
loop terminates now even if a plugin writes it that way, but it is still the
wrong shape.

### Forms

One text field is enough to add a feed and nowhere near enough to edit a rule
with a dozen settings on it. `ui_form` describes the controls you want; the
window draws them and hands the values back in one go.

`kind` is one of:

| `kind` | Control | Value |
|---|---|---|
| `text` | A text field | What was typed |
| `number` | A text field that only takes digits | Still a string — parse it yourself |
| `check` | A checkbox; `label` goes beside it, not above | `"1"` or `""` |
| `choice` | A dropdown over `options` | The entry chosen |

`options` is one entry per line and is ignored by every other kind. `hint` draws
a line of explanation under the control, or nothing when empty. A `check` with
`configure = true` has a gear after it, for settings of that checkbox's own:
clicking it calls `on_ui_form_configure(form_id, field_id, values)` with the
form as it stands, so the plugin can put up the other form and come back to
this one as it was left.

**Every value arrives as a string**, a checkbox included, so a script reads them
all the same way. Saving calls `on_ui_form(form_id, values)` with a map of field
id to value; Cancel calls `on_ui_form_cancel(form_id)`. Neither closes the form
for you — call `ui_form_close()` when you are ready, which is what lets a
rejected form stay up with what was typed still in it.

A form REPLACES the lists while it is up, in the window and in the web
interface alike. That is deliberate: it is a different thing to be doing, and
half a list behind a form is neither. It also means the redraw a plugin does on
a timer will not disturb one — the window only re-pushes a form whose fields
have actually changed, so it cannot wipe out what somebody is typing.

An empty field list closes the form, so `ui_form(id, title, [])` and
`ui_form_close()` do the same thing.

A plugin whose only surface is its settings needs no `ui_window`: a form shows
in a window of its own, titled with the form's title, which closes with the
form. Preferences then has no *Open* button for it - there would be nothing to
open.

### Reaching your plugin

Nothing appears anywhere unless the script asks for it. There are two ways to
give the user a way in, and they mean different things:

**`ui_menu(title, items)`** puts a dropdown of your own in the main window's
menu bar, after File, View and Help. An empty `title` falls back to the
plugin's name. Choosing an item calls `on_ui_menu(id)`. This is where a plugin
puts the things a person does with it — "Feeds…", "Check now".

**`ui_file_menu(items)`** puts your items on the context menu of a *file*, in
a torrent's details panel and on the matching row in the web interface. Using
one calls `on_file_menu(id, hash, index, name)`. This is the only place a
plugin draws outside its own window, and it is deliberately the smallest shape
that works: items, no submenus, no icons, no say in where they go.

They go **below** NanoTorrent's own *Open file*, under a separator, in the
order the plugins sort by name. You cannot get above it or replace it.

Items are labelled with your plugin's name — "Player: Play", not "Play". That
is not decoration. A menu item is text of your choosing appearing inside
NanoTorrent's own window, which is the shape of every convincing phishing
prompt ever written; the prefix means an item reading "Verify your password" is
at least visibly somebody's. The name shown is your file's stem with its first
letter capitalised, and nothing else about it is touched — `my-tool.rhai` reads
as "My-tool", not "My Tool".

The same list is offered on every file. The host draws the menu before it knows
which file it will be used on, so a plugin that only handles videos checks the
name it is given in `on_file_menu` and says why, rather than expecting the item
to hide itself.

**`ui_configurable(true)`** puts a cog on the plugin's row in
Preferences ▸ Plugins, which calls `on_ui_configure()`. That is for a plugin
that will not work until it is set up — the RSS reader has no feeds until you
give it one. It is not a second way to open your window: declare it only if
there is genuinely something to configure, or the cog becomes noise on every
row.

Both appear only once the plugin is **loaded and has actually declared them**,
so a plugin that is ticked but still waiting for approval offers neither. They
are always drawn, greyed out when you have not asked for them — a row that
changes shape between plugins reads as something broken.

**`ui_icon(path)`** gives your plugin its own mark beside its name, once it is
running with a window. The argument is SVG path data on a **16×16** grid:

```rhai
ui_icon("M 4 2 L 14 8 L 4 14 Z");     // a play triangle
```

One string, both front ends — the desktop hands it to Slint's `Path` and the
web interface to `<svg><path d="">`, which read the same syntax. So it is sharp
at any size in either, and takes its colour from the theme rather than carrying
one of its own.

Two things to know. **Straight lines only** in practice: Slint's `Path` does not
lean on SVG arc support, so `A` commands are best avoided — the shipped RSS
icon is three rising bars rather than the usual arcs for exactly this reason.
And the string is **checked before it is stored**: anything that is not path
data — a tag, an `&`, a quote, or more than 2 KB of it — is dropped and your
plugin falls back to its initial. That is not a restriction, since none of those
mean anything in path data; it is what lets the web interface put your icon in
its markup without having to trust it.

**One dropdown per plugin**, and that is structural rather than a rule the host
checks: a plugin holds a single menu title and a single item list, so calling
`ui_menu` twice replaces the menu instead of adding another. There is no
arrangement of calls that puts two of your titles in the bar. A menu is capped
at 20 items for the same reason — the bar is shared with the application's own
menus, and a dropdown taller than the screen covers the client rather than
extending it. Items past the cap are dropped with a line in the log.

### More of the main window

Four more places, all text and all yours only by name — none takes a layout,
a colour or a control:

**`ui_torrent_menu(items)`** adds items to the torrent list's right-click menu,
under NanoTorrent's own and labelled with your name like the file menu's. The
click is `on_torrent_menu(id, hashes)` with **every selected torrent**, so
"send these three to my NAS" is one call. The web interface offers the same
items on a row's right-click.

**`ui_status_bar(text)`** puts one short line in the status bar after the
client's own readings, and in the web interface's header. Line breaks become
spaces and it is cut at 120 characters: the bar is shared.

**`ui_details_tab(title)`** gives the details panel a *Plugins* tab — it only
exists while some plugin has a section there — with a heading of yours on it.
Whenever the tab shows a torrent you get `on_details(hash)`, and answer with
`ui_details(hash, [#{ label, value }])` (up to 50 lines). The hash is part of
the answer so a late one for the torrent before is not shown under this one.

```lua
ui_details_tab("Disk guard")
function on_details(hash)
  local t = torrent(hash)
  if t then ui_details(hash, { { label = "Free here", value = tostring(free_space(hash)) } }) end
end
```

**`ui_column(title)`** adds a column to the torrent list, and
`ui_column_values(#{ hash: text })` fills it — the whole column each time, so a
torrent you leave out shows blank rather than stale. It can be moved, sized and
sorted like the others. Several plugins with a column share one, captioned
*Plugins*, with their texts joined.

A plugin can have a menu and no window, a window and no menu, or neither. They
are separate declarations. A plugin with file-menu items needs no window at
all — `docs/plugins/player.rhai` has one only because its settings form has to
be drawn somewhere.

### Two lists

`ui_groups` adds a second list *above* the main one, for when the main list is
showing the contents of something the user picks: feeds, categories, accounts.
Clicking one calls `on_ui_group(id)`. Leave it empty and the window is the
single-list one it was before.

Which row is current is the plugin's to decide, not the window's — set
`selected: true` on it when you redraw. The window does not remember a
selection of its own, so the two can never end up disagreeing after a reload.

The shape is fixed — a list, a text field, some buttons — and there is no
layout language. That is deliberate: a plugin says what goes in the window and
NanoTorrent decides how it looks, so a script cannot draw something that passes
for part of the client asking for a password. In a headless run every `ui_*`
call draws nothing and the host says so once in the log, rather than failing.

`remove` takes two arities rather than a default argument: Rhai has no optional
parameters, and `remove(hash)` deleting files by accident is a mistake a plugin
author only makes once.

These are the same verbs the web API exposes, deliberately: a plugin cannot
reach anything an authenticated web client could not.

## Deciding about an add

`on_torrent_adding(info)` is asked about **every** torrent before the engine
sees it — from the Add dialog, the web interface, a watched folder, a magnet
link handed to a second instance, or another plugin. Not torrents imported from
another client: those arrive with their data already on disk. It needs `add`: deciding
where a torrent goes is adding it.

`info` is `#{ name, hash, size, files, magnet, save_path, label, paused }`:
`files` is up to 1,000 `#{ path, size }`, `hash` is `()` for a v2-only
torrent, `size` is `0` and `files` empty for a magnet, and `magnet` is `()`
for a `.torrent`. Answer with:

- nothing (or `()`/`nil`) — no change;
- `false` — refuse it;
- a map, of any of `reject` (`true`, or the reason as text), `save_path`,
  `label` (an existing label's name; `""` for none) and `paused`.

```lua
-- permissions: add
function on_torrent_adding(t)
  for _, f in ipairs(t.files) do
    if f.path:lower():find("%.exe$") then return { reject = "has a program in it" } end
  end
  if t.name:find("S%d%dE%d%d") then return { save_path = t.save_path .. "/TV", label = "TV" } end
end
```

Plugins are asked in load order, each seeing the torrent as the ones before
left it; the first refusal ends it, and is shown to whoever added it as an
error naming your plugin. The add waits up to ten seconds for the answer and
then goes ahead as it was — so a plugin cannot swallow torrents by hanging —
and nothing waits at all while no plugin defines the handler. That makes it a
filter, not a wall: plugins share one thread, so another plugin busy for ten
seconds, or a burst of adds a slow handler cannot keep up with, lets adds
through unasked. A rule that must never be broken belongs in the client's own
settings, not in a plugin.

## Search engines

A plugin with `search` (and `network`, to reach a site) can be an engine in
the Search window — *View ▸ Search…* on the desktop, the magnifier in the web
interface. Both appear once some plugin has called `search_engine`.

```lua
-- permissions: search, network
search_engine("Example", { "movies", "tv" })

function on_search(query, category)
  for page = 1, 3 do
    local r = http_get("https://example.org/api?q=" .. query .. "&page=" .. page)
    if not r.ok then return end
    local rows = {}
    for _, item in ipairs(parse_json(r.body).items or {}) do
      rows[#rows + 1] = { name = item.title, link = item.magnet, size = item.size,
                          seeds = item.seeders, leechers = item.leechers,
                          desc_link = item.url, pub_date = item.added }
    end
    if not search_results(rows) then return end   -- the search was stopped
  end
end
```

| Function | |
|---|---|
| `search_engine(title)` / `search_engine(title, categories)` | Offer an engine. Categories are qBittorrent's: `all`, `anime`, `books`, `games`, `movies`, `music`, `pictures`, `software`, `tv`; `all` is always there and unknown ones are dropped |
| `search_engines([#{ id, title, categories }])` | Offer several engines at once, in place of any offered before — one per site a plugin knows, so each can be picked on its own. `id` is yours (no `/`); `on_search` gets it as a third argument. An empty list offers none |
| `search_results([#{ name, link, size, seeds, leechers, desc_link, pub_date }])` | Add rows to the search you are running. `name` and `link` are required; `size` is bytes or text such as `"1.4 GB"`; `pub_date` is seconds since 1970, shown as the *Published* date. `false` when you are not in a search or it was stopped — stop fetching then |

`on_search(query, category)` runs on the plugin thread, one engine after
another, and may call `search_results` as often as the site has pages; rows
appear in the window as they arrive. A search keeps up to 5,000 results. An
engine offered through `search_engines` is asked with
`on_search(query, category, id)` - in Rhai, define it with all three - and
only for a category it offered.

`link` is a magnet link or a `.torrent` URL. Choosing a result adds it — unless
your plugin defines `on_search_download(link)`, which is then called instead,
for a site where getting the file takes a login or a page to scrape. `desc_link`
is opened in the browser, and only if it is an `http` or `https` address.

### The shipped search engine

[`search.lua`](plugins/search.lua) offers each index ticked in its
**Configure** window as an engine of its own (`search_engines`), so the Search
window can ask one or all of them. Configure has a checkbox per index; one
with settings of its own has a gear after it - AniRena's, for an optional API
key, and Torznab's, for the server's address and API key. An index declares them as `settings` in the
`INDEXES` table. Every site is ticked until you say
otherwise; Torznab is not, since it needs a server first. Each engine offers
the categories its site can narrow to.

It replaces `torznab.lua`, shipped up to 0.5.0. A profile that has it keeps
it, and Preferences warns on its row while both are switched on: they would
ask the same server twice.

| Index | Reads | Categories |
|---|---|---|
| The Pirate Bay | apibay.org's JSON API, up to 100 results | all but anime |
| LimeTorrents | its search pages, up to four | anime, games, movies, music, software, tv |
| Torrents.csv | its JSON API, up to 100 results | none |
| Internet Archive | its search API, items with a torrent, up to 300 | books, movies, music, pictures, software |
| YTS | its JSON API, each quality of a film a result | movies |
| Nyaa | its search feed (RSS), up to 75 results | all |
| AniRena | its search pages, up to three of 100 - or, with an API key from your AniRena profile under its gear, its API, with magnet links and the seed counts of outside trackers too | all |
| Torznab | a Jackett or Prowlarr server you set up | all but pictures |

Each index is one entry in the script's `INDEXES` table — a name, the
categories it serves in its own spelling, and a `search(query, filter)`
function — so adding a site is adding an entry. Every request says who is
asking with `User-Agent: NanoTorrent`.

A site that moves or changes its pages breaks its index, not the others: the
`update:` line brings the fixed script through *Check for updates*. Sites
behind a browser check (Cloudflare's "Just a moment…") — EZTV, TorLock and
1337x among them — cannot be read by a plugin at all; a Jackett or Prowlarr
server with FlareSolverr reaches them, through the Torznab index.

The two that read web pages (LimeTorrents, and AniRena without a key) split
the page with plain
`find` and read each row with `regex_captures`: the page is a stranger's text,
and that is what the [Lua](#lua-plugins) section advises.

## Lua plugins

A `.lua` file is a plugin exactly as a `.rhai` file is: the same folder, the
same handlers, the same functions, the same permissions and approval. The
shipped [`diskguard.lua`](plugins/diskguard.lua) is the one to copy — it pauses
downloads when the disk is nearly full, using `free_space`, `tick_every`, a
form and `data_*`.

```lua
-- permissions: read, notify

local done = 0   -- top-level state: visible to handlers AND to helpers

local function announce(name)
    notify(t("done_title"), t("done_body", name, tostring(done)))
end

function on_torrent_completed(hash, name)
    done = done + 1
    announce(name)
end
```

What reads differently from the Rhai tables above:

| Rhai | Lua |
|---|---|
| `#{ id: "x", label: "X" }` | `{ id = "x", label = "X" }` |
| `[1, 2, 3]` — counts from 0 | `{ 1, 2, 3 }` — counts from 1 |
| `()` | `nil` |
| `a + "text"` | `a .. "text"` |
| `fn on_tick() { }` | `function on_tick() end` |

- **Handlers are global functions**, found by name. Lua has no fixed arity, so
  a handler that ignores its arguments is still called. `local function` is a
  helper, not a handler.
- **Top-level `local`s are visible everywhere in the file**, helpers included —
  the Rhai rule that only handlers can see the scope does not apply.
- **Missing arguments are `nil`.** `remove(hash)` and `remove(hash, nil)` are
  the same call; too *many* arguments is an error naming the function.
- **`print` writes to the log**, as `log` does.
- An empty table is an empty list as far as the host is concerned, so
  `ui_rows({})` clears the rows.
- Numbers keep their kind: integers arrive as integers (`math.type(x) ==
  "integer"`), and a whole-number float is accepted wherever a host function
  wants an integer.

**What the sandbox holds.** `table`, `string`, `utf8`, `math` and `coroutine`,
and the base library without `load`, `loadfile`, `dofile` and
`collectgarbage`. There is no `io`, `os`, `package` or `debug`, and no
`string.dump`: no way to the file system, to other processes or to bytecode.
`require` is NanoTorrent's own and reads only `lib/` (see
[Distributing a plugin](#distributing-a-plugin)). The instruction budget counts
Lua instructions, so it cannot see inside one C call or into a finalizer,
where Lua turns its hooks off; the ways into a call that would never end are
closed instead — a metatable with `__gc` is refused, and so are `string.rep`
past the memory limit and `table.move` over more than ten million slots. Each plugin has its own Lua state, so one plugin cannot see or change
another's globals.

**Use `regex_*` on text you did not write.** Lua's own patterns
(`string.find`, `match`, `gmatch`, `gsub`) run inside one C call that the
instruction budget cannot interrupt, and some patterns backtrack — a hostile
title against a careless pattern can stall the plugin thread for a long time.
It cannot stall the client (plugins have their own thread), but it stops every
plugin until it finishes or the [watchdog](#limits) switches it off. The `regex_*` functions are linear-time whatever the
pattern, so use them for feed titles, file names and anything else a stranger
chose; keep Lua patterns for your own fixed strings.

## Distributing a plugin

**As source. There is no compiled form.** Rhai has no serialised-AST or
bytecode format to ship, and Lua bytecode is refused — a `.lua` file is loaded
as text only — so a plugin is exactly one `.rhai` or `.lua` file that someone
copies into their plugins folder.

For this design that is the right way round rather than a limitation. The
permission header is only trustworthy because it is read from the same text
that will run; a pre-compiled blob would make the declaration unverifiable and
put the user's decision on something they cannot read. Distribute the script,
and let people see what they are approving.

Practical notes:

- One file, one plugin — but code can be shared. Put it in the `lib` folder
  inside the plugins folder: `lib/util.rhai` is `import "util" as util;` in
  Rhai, `lib/util.lua` is `local util = require("util")` in Lua. The name is a
  bare word (letters, digits, `_`, `-`), so `lib` is all a script can reach —
  not a path, not the plugins themselves. A library runs inside the plugin
  that loaded it, with that plugin's permissions and limits; Lua runs it once
  per plugin and keeps what it returned. Files in `lib` are never loaded as
  plugins.
- The **file name is the plugin's identity** — it is what is shown in
  Preferences, what the log lines say, and the key the approval is stored
  under. Renaming a plugin re-asks for approval. Pick something specific:
  `example`, `rss`, `player`, `diskguard` and `search` are already taken by
  the shipped ones. A `.rhai` and a `.lua` with the same name are one name: the first
  alphabetically (the `.lua`) loads, and Preferences shows the other with an
  error saying why.
- Put the permission line where a reader will see it, and say in a comment why
  you need each one. It is the first thing anyone installing your plugin reads.

### Installing and updating

Preferences ▸ Plugins installs a plugin from a file or from a URL, and the web
interface's Plugins dialog does the same. A `name_translations.json` beside it
comes too. Installing is copying after checks — a bare name, `.rhai` or
`.lua`, at most 1 MB, UTF-8, and it compiles — and grants nothing: a plugin
that asks for permissions waits for approval as one copied in by hand does. One
installed from the **web interface** waits for approval on the desktop even if
it asks for nothing, since someone other than the person at the machine chose
it. An install never replaces a plugin that is already there, because the
approval stored for that name would carry over to code nobody approved.

Replacing is what updates are for. Two more header lines make them work:

```lua
-- permissions: read, network
-- version: 1.2.0
-- update: https://example.org/plugins/myplugin.lua
```

Code is fetched over `https://` only — an install URL or an `update:`
address on plain `http://` is refused, since anyone on the way could swap
it. *Check for updates* fetches each plugin's `update` address and installs the
copy there if its `version` is higher (dotted numbers, compared as numbers:
1.10 is newer than 1.9). An update that asks for different permissions is held
until they are approved again, like any edit to the header.

## Limits

Every Rhai handler call runs under a ceiling: 500,000 Rhai operations, 64 call
levels, 64 expression depth (32 inside a function), 50,000-element arrays and
maps, and strings of twice the 4 MB HTTP ceiling. Each Rhai plugin may hold
64 MB in all - what its scope keeps and what its closures capture included -
and a call that would go past it stops with "the plugin holds more than 64 MB".

Every Lua call — the top level included — may run 10 million VM instructions,
and each plugin's Lua state may hold 64 MB. Lua's own nesting limits apply as
they are.

That last pair is deliberately one number and not two. `http_get` hands the
response body back as a string, so the string ceiling has to be able to hold a
whole response with room to build something from it — otherwise a fetch inside
the documented limit produces a value the engine refuses to hold, and every
feed above the smaller number fails with an error its author cannot act on. A script that loops
forever is killed at the limit and the error is logged — it cannot hang the
client. In Lua, catching that error does not buy more time: `pcall`, `xpcall`
and `coroutine.resume` hand it straight back.

Plugins run on their own thread, so a slow one delays other plugins but never
the UI, the session or a web request. Handlers are called in alphabetical order
by filename.

**The watchdog.** Some waits no budget can see: a host call such as `http_get`
waiting on a server, a Lua pattern backtracking inside one C call. A handler
(or a top level) still running after **60 seconds** is given up on: that plugin
is switched off, the window says why, and the other plugins start again on a
fresh thread, as after a reload. The stuck call cannot be killed - it is left
to finish unseen, and the plugin's code does nothing more when it does. Switch
the plugin back on in Preferences to try again. Sixty seconds is two HTTP
timeouts; a handler that needs more fetches than that should spread them over
ticks.

## When something goes wrong

A plugin that fails to compile, or throws from a handler, is logged and
skipped. It does not stop other plugins from running, and it does not stop
NanoTorrent from starting.

Preferences ▸ Plugins shows a compile error next to the plugin, with the line
and column. A plugin that fails stays **ticked** — that it is broken is a fact
about the script, not a setting to be undone on your behalf.

Everything else goes to the log: `log()` output is tagged `plugin`, and load
decisions are recorded as they are made.

```
INFO  loaded plugin ratio-keeper with: read, control
WARN  plugin tidy-up is waiting for approval of: read, storage, remove
ERROR plugin broken-thing: Syntax error: ... (line 2, position 32)
INFO  plugin: hello from my script
```

Note that the Preferences tab checks whether a plugin **compiles**; it does not
run its top-level statements, because opening a settings dialog must not have
side effects. A script that compiles and then fails on its first line shows up
in the log, not in the dialog.

## What plugins deliberately cannot do

`run` and `open` exist, behind `execute`. They did not, and the reasoning
against them was that no prompt makes "execute arbitrary programs" a decision
anybody can sensibly consent to. What changed is not that argument — it is who
is being asked. A permission shown in plain language, held until approved, held
again when the script edits its own header, and logged on every use is the same
consent the other twelve permissions rest on. Refusing it did not make plugins
safer; it made the useful ones impossible and pushed people to run the scripts
outside NanoTorrent, where nothing is declared, approved or logged at all.

File reading and file writing are still not offered. A plugin has `data_*` for
its own state and `stream_url` for handing one file to a player, and neither
turns into a general read of your disk.

Four things the web interface can do that a plugin still cannot, each for a
reason rather than an oversight:

- **Change application settings** — beyond the transfer limits, under `speed`.
  A plugin that could write settings could move the save path or switch off
  the network kill switch, which is privilege escalation wearing a convenience
  hat. Reading them is not offered either, because the settings include the
  proxy host and the web interface's own configuration.
- **Create a torrent.** Creating one means hashing a path on disk, which is an
  indirect read of the file system this API deliberately closes.
- **Read file contents.** `stream_url` hands a *player* a URL; the bytes go
  from the session to the player without passing through the script. A plugin
  never sees them.
- **Draw anything of its own shape.** Its window is a list, a text field and
  some buttons, and its items on a file's context menu are text and nothing
  else. There is no layout language and no way to place a control, so a script
  cannot draw something that passes for part of the client asking for a
  password.

Beyond its window, a plugin can add text to the places listed in
[More of the main window](#more-of-the-main-window) and engines to the Search
window, and nothing else — it cannot add to the toolbar, change the client's
own controls or draw anywhere in a shape of its own. What a plugin changes in the session still shows up in both
surfaces, because both read the same session — a torrent a plugin pauses reads
as paused everywhere.

A headless run has no desktop window, so a plugin's window, menus and the
rest appear in the web interface only; everything else in a plugin works the
same.

A click in a browser on a plugin holding `execute` runs it on the *server*.
That is the same trust as installing the plugin there in the first place, and
the web interface is authenticated, but it is worth knowing before granting
`execute` on a machine you log into remotely. What a browser cannot do is
**type** into such a plugin: its settings form, its Configure button and text
from its input field are taken from the desktop only, because that is where a
program and its arguments come from — otherwise the web password would choose
what `execute` runs. Its menu items and plain buttons still work from the
browser. And for every plugin, a form's values are taken only for the form
that is open.
