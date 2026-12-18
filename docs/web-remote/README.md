# Web remote

The optional HTTP interface (`src/webui/index.html`), rendered by Chromium (Brave 158)
headless against a live headless NanoTorrent with three synthetic torrents in
three different states. No screen interaction is involved - headless opens no
window, so these can be regenerated while someone else is using the machine.

| File | View |
|---|---|
| `01-dark.png` | Dark theme, desktop width |
| `02-light.png` | Light theme, desktop width |
| `03-mobile.png` | Dark theme at 420px, the phone case |
| `04-add-dialog.png` | Add torrent dialog |
| `05-folder-browser.png` | Server-side folder browser |

## Regenerating

`tools/visual-web.mjs` takes all five, as `main-dark.png`, `main-light.png`,
`mobile.png`, `add-torrent.png` and `folder-browser.png`. The Visual check
workflow runs it on every platform and uploads them in each artifact's `web/`
folder; its header says how to run it by hand against a portable test copy.
Playwright passes the Basic-auth credentials itself and waits for the page's
own elements, so there is no proxy and no fixed sleep to get wrong.

## Keep real data out of these

`05-folder-browser.png` browses the machine's own filesystem, so it will happily
show whatever is in `~/Downloads`. It is pointed at an isolated test folder
containing only synthetic directories. Check any regenerated shot before
committing it.
