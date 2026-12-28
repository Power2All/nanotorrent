// The web interface in a real browser, for the Visual check workflow
// (.github/workflows/visual.yml): screenshots into web/, and checks that fail
// the step when something does not work.
//
// Drives the browser already installed on the runner through Playwright -
// Edge on Windows, Chrome elsewhere (BROWSER_CHANNEL) - so nothing is
// downloaded but playwright-core itself, from PW_DIR.
//
// Expects NanoTorrent running with its web interface on WEB_URL, Basic auth
// WEB_USER / WEB_PASS.
//
// By hand, against a portable test copy - never a real profile:
//   PW_DIR=<dir with node_modules/playwright-core> BROWSER_PATH=/usr/bin/chromium \
//   WEB_URL=http://127.0.0.1:18089/ WEB_USER=admin WEB_PASS=... node tools/visual-web.mjs
// Screenshots land in ./web.

import { createRequire } from "node:module";
import { mkdirSync } from "node:fs";
import { join } from "node:path";
import { makeTorrent } from "./visual-torrent.mjs";

const { chromium } = createRequire(join(process.env.PW_DIR, "x.js"))("playwright-core");
const url = process.env.WEB_URL;
const out = "web";
mkdirSync(out, { recursive: true });

const failures = [];
function check(ok, what) {
  console.log(`${ok ? "ok  " : "FAIL"} ${what}`);
  if (!ok) failures.push(what);
}

const headOrder = (page) =>
  page.$$eval("#head th", (ths) => ths.map((th) => Number(th.dataset.col)));
const firstRowOrder = (page) =>
  page.$$eval('#rows tr:has-text("visual-check-web") td', (tds) => tds.map((td) => Number(td.dataset.col)));
const same = (a, b) => JSON.stringify(a) === JSON.stringify(b);
// Downloaded and Uploaded (9, 10) sit by the speeds; the plugin column (11,
// hidden while no plugin fills it) comes last. Mirrors DEFAULT_ORDER in
// src/webui/index.html.
const DEFAULT = [0, 1, 2, 3, 4, 5, 9, 10, 6, 7, 8, 11];

// BROWSER_PATH instead, to run this by hand against any Chromium-based browser.
const browser = await chromium.launch(process.env.BROWSER_PATH
  ? { executablePath: process.env.BROWSER_PATH }
  : { channel: process.env.BROWSER_CHANNEL });
console.log(`browser: ${process.env.BROWSER_CHANNEL} ${browser.version()}`);
try {
  for (const scheme of ["dark", "light"]) {
    const context = await browser.newContext({
      colorScheme: scheme,
      viewport: { width: 1366, height: 768 },
      httpCredentials: { username: process.env.WEB_USER, password: process.env.WEB_PASS },
    });
    const page = await context.newPage();
    page.on("pageerror", (e) => check(false, `[${scheme}] script error: ${e.message}`));
    await page.goto(url);
    await page.waitForSelector("#head th");

    if (scheme === "dark") {
      // --- Add dialog: the file list with a priority per file (issue #40) ---
      await page.click("#btn-add");
      await page.setInputFiles("#add-file", makeTorrent("visual-check-web").path);
      const prio = await page.waitForSelector("#add-files select.f-prio", { timeout: 20000 }).catch(() => null);
      check(!!prio, "the Add dialog lists the torrent's files with a priority each");
      await page.screenshot({ path: `${out}/add-torrent.png` });
      // The server-side folder browser, over the Add dialog. On a runner it
      // lists the runner's own disk - never run this against a real profile's
      // machine and commit the shot unchecked.
      // A runner's Downloads may be empty, or missing (then the browser opens
      // at the nearest folder that exists) - either way it says where it is,
      // and one level up there are folders: home always holds Downloads.
      await page.click("#add-browse");
      const opened = await page.waitForSelector("#browser-path:not(:empty)", { timeout: 10000 }).catch(() => null);
      check(!!opened, "the folder browser opens at a folder");
      if (opened) await page.click("#browser-up");
      const listed = await page.waitForSelector("#browser-list button", { timeout: 10000 }).catch(() => null);
      check(!!listed, "the folder browser lists folders");
      await page.screenshot({ path: `${out}/folder-browser.png` });
      await page.click("#browser-cancel");
      if (prio) await prio.selectOption("3");
      await page.click("#add-ok");
      await page.waitForSelector("#rows tr", { timeout: 20000 }).catch(() => null);
    }
    await page.waitForTimeout(2500);
    check((await page.$$("#rows tr")).length > 0, `[${scheme}] the torrent is listed`);
    await page.screenshot({ path: `${out}/main-${scheme}.png` });
    if (scheme === "dark") {
      // The phone layout, 420px wide.
      await page.setViewportSize({ width: 420, height: 800 });
      await page.waitForTimeout(500);
      await page.screenshot({ path: `${out}/mobile.png` });
      // Fixed-width columns used to leave the name nothing on a phone.
      const nameWidth = await page.$eval('#head th[data-col="0"]', (th) => th.getBoundingClientRect().width);
      check(nameWidth >= 150, `on a phone the name column keeps its room (${Math.round(nameWidth)}px)`);
      await page.setViewportSize({ width: 1366, height: 768 });
    }
    if (scheme === "light") { await context.close(); continue; }

    // --- a colour set per state reaches the list (the workflow sets
    // color-downloading to #ff00ff; the torrent has no peers, so it is
    // downloading) ---
    const ink = await page.$eval('#rows tr:has-text("visual-check-web")', (tr) => getComputedStyle(tr).color).catch(() => "");
    check(ink === "rgb(255, 0, 255)", `a colour set for a state colours the row (${ink})`);

    // --- column order: the header menu ---
    check(same(await headOrder(page), DEFAULT), "columns start in the default order");
    const totals = await page.$$eval('#rows tr:has-text("visual-check-web") td[data-col="9"], #rows tr:has-text("visual-check-web") td[data-col="10"]', (tds) => tds.map((td) => td.textContent));
    check(totals.length === 2 && totals.every((t) => /\d/.test(t)), `Downloaded and Uploaded show amounts (${totals})`);
    await page.click('#head th[data-col="1"]', { button: "right" });
    await page.waitForSelector("#col-ctx");
    await page.screenshot({ path: `${out}/header-menu.png` });
    await page.click("#col-ctx button:nth-child(1)");          // Move column left
    check(same((await headOrder(page)).slice(0, 2), [1, 0]), "Move column left moves Size before Name");
    check(same((await firstRowOrder(page)).slice(0, 2), [1, 0]), "the rows follow the header");
    await page.screenshot({ path: `${out}/columns-moved.png` });

    // --- dragging a header ---
    const target = await page.$('#head th[data-col="3"]');
    const box = await target.boundingBox();
    const from = await (await page.$('#head th[data-col="0"]')).boundingBox();
    await page.mouse.move(from.x + 30, from.y + from.height / 2);
    await page.mouse.down();
    await page.mouse.move(box.x + box.width - 4, box.y + box.height / 2, { steps: 12 });
    // Mid-drag: the line on Status's right edge, where Name will land.
    check(!!(await page.$('#head th[data-col="3"].drop-after')), "while dragging, a line marks where the column will land");
    await page.screenshot({ path: `${out}/column-drag.png` });
    await page.mouse.up();
    check(!(await page.$("#head th.drop-after, #head th.drop-before")), "the line goes once the column is let go");
    const dragged = await headOrder(page);
    check(dragged.indexOf(0) === dragged.indexOf(3) + 1, `dragging Name onto Status's right half puts it after Status (${dragged})`);

    // --- it is remembered, and Reset puts it back ---
    await page.reload();
    await page.waitForSelector("#head th");
    check(same(await headOrder(page), dragged), "the order survives a reload");
    await page.click('#head th[data-col="2"]', { button: "right" });
    await page.click("#col-ctx button:nth-child(3)");          // Reset order of columns
    check(same(await headOrder(page), DEFAULT), "Reset order of columns puts them back");

    // --- a click still sorts ---
    await page.click('#head th[data-col="1"]');
    check(!!(await page.$('#head th[data-col="1"] .arrow')), "a click on a header still sorts by it");

    // --- the details dialog's Files tab, priorities in it ---
    await page.click(`#rows tr:has-text("visual-check-web") button[title="${await page.evaluate(() => T.details)}"]`);
    const det = await page.waitForSelector("#tdet-files select", { timeout: 15000 }).catch(() => null);
    check(!!det, "the details dialog shows a priority per file");
    await page.screenshot({ path: `${out}/details-files.png` });
    await page.keyboard.press("Escape");

    // --- Preferences drawer ---
    await page.click("#btn-prefs");
    await page.waitForTimeout(1500);
    await page.screenshot({ path: `${out}/preferences.png` });

    // --- a state colour: the built-in code as the placeholder, a picker, and
    // only "#" and hex digits typed in (nothing is saved) ---
    const field = page.locator('[title="color-seeding"] input[type="text"]');
    await field.scrollIntoViewIfNeeded();
    const ph = await field.getAttribute("placeholder");
    check(/^#[0-9a-f]{6}$/.test(ph || ""), `an empty colour shows the built-in code (${ph})`);
    check(await page.locator('[title="color-seeding"] input[type="color"]').count() === 1, "a colour has a picker");
    await field.pressSequentially("zz12AB#34gg56");
    const typed = await field.inputValue();
    check(typed === "#12ab34", `only "#" and hex digits get typed in (${typed})`);
    // A colour pasted in another spelling replaces what is there.
    await field.evaluate((el) => {
      const data = new DataTransfer();
      data.setData("text/plain", "rgb(163, 113, 247)");
      el.dispatchEvent(new ClipboardEvent("paste", { clipboardData: data, bubbles: true, cancelable: true }));
    });
    const pastedIn = await field.inputValue();
    check(pastedIn === "#a371f7", `a pasted colour replaces the field (${pastedIn})`);
    await page.screenshot({ path: `${out}/preferences-colors.png` });
    await context.close();
  }
} finally {
  await browser.close();
}

if (failures.length) {
  console.log(`\n${failures.length} check(s) failed`);
  process.exit(1);
}
