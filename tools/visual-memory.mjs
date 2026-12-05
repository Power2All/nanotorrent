// Memory over a working session, for the Visual check workflow
// (.github/workflows/visual.yml): NanoTorrent started with its window, then
// three identical rounds of adding torrents, watching them and removing them
// through the web interface while the window refreshes every second.
//
// The first round may grow - caches fill, the allocator takes what it keeps.
// Rounds two and three do the same work again, so memory that still climbs
// there is not coming back: a leak. That fails the step; the numbers
// themselves (memory/report.txt, memory/samples.csv) are for keeping an eye
// on, not a verdict.
//
// Expects the profile's web interface on: WEB_URL, WEB_USER, WEB_PASS. G is
// the program. HEADLESS=1 to leave the window out.

import { spawn, execFileSync } from "node:child_process";
import { mkdirSync, writeFileSync, openSync } from "node:fs";
import { makeTorrent } from "./visual-torrent.mjs";

const G = process.env.G || "./target/release/nanotorrent-gui";
const url = process.env.WEB_URL;
const auth = "Basic " + Buffer.from(`${process.env.WEB_USER}:${process.env.WEB_PASS}`).toString("base64");
const ROUNDS = 3;
const PER_ROUND = 20;
// How much rounds two and three together may add. Generous: allocators keep
// freed memory in pools of their own, and a runner is a noisy neighbour. A
// leak in something done per torrent or per refresh is well past it.
const LEAK_MB = Number(process.env.LEAK_MB || 24);

mkdirSync("memory", { recursive: true });
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const api = (path, init = {}) =>
  fetch(url + path, { ...init, headers: { Authorization: auth, "Content-Type": "application/json", ...init.headers } });

const log = openSync("memory/app.log", "w");
const app = spawn(G, process.env.HEADLESS ? ["--headless"] : [], { stdio: ["ignore", log, log] });

// Resident memory of the app, in MB: what the system has to give it.
function residentMb() {
  try {
    if (process.platform === "linux") {
      const status = execFileSync("cat", [`/proc/${app.pid}/status`], { encoding: "utf8" });
      return Number(/VmRSS:\s+(\d+)/.exec(status)[1]) / 1024;
    }
    if (process.platform === "darwin") {
      return Number(execFileSync("ps", ["-o", "rss=", "-p", String(app.pid)], { encoding: "utf8" })) / 1024;
    }
    const bytes = execFileSync("powershell", ["-NoProfile", "-Command", `(Get-Process -Id ${app.pid}).WorkingSet64`], { encoding: "utf8" });
    return Number(bytes) / 1024 / 1024;
  } catch {
    return NaN;
  }
}

const samples = [];
const start = Date.now();
let phase = "start";
const sampler = setInterval(() => samples.push([((Date.now() - start) / 1000).toFixed(1), phase, residentMb().toFixed(1)]), 1000);

let failed = false;
try {
  let up = false;
  for (let i = 0; i < 90 && !up; i++) {
    up = await api("api/session").then((r) => r.ok, () => false);
    if (!up) await sleep(1000);
  }
  if (!up) throw new Error("the web interface did not come up");

  phase = "settle";
  await sleep(15000);
  const baseline = residentMb();
  const after = [];
  for (let round = 1; round <= ROUNDS; round++) {
    phase = `round ${round}`;
    for (let i = 0; i < PER_ROUND; i++) {
      // A new name each time is a new torrent: nothing is reused between them.
      const t = makeTorrent(`memory-check-${round}-${i}`);
      const add = await api("api/torrents", {
        method: "POST",
        body: JSON.stringify({ torrent_file: t.bytes.toString("base64"), start: true }),
      });
      if (!add.ok) throw new Error(`adding failed: ${add.status} ${await add.text()}`);
      for (let k = 0; k < 8; k++) {
        await api("api/torrents").then((r) => r.text());
        await sleep(150);
      }
      await api(`api/torrents/${t.hash}/files`).then((r) => r.text());
      await api(`api/torrents/${t.hash}/peers`).then((r) => r.text());
      const del = await api(`api/torrents/${t.hash}?delete_files=true`, { method: "DELETE" });
      if (!del.ok) throw new Error(`removing failed: ${del.status} ${await del.text()}`);
    }
    phase = `rest ${round}`;
    await sleep(10000);
    after.push(residentMb());
  }

  const peak = Math.max(...samples.map((s) => Number(s[2])).filter(Number.isFinite));
  const growth = after[ROUNDS - 1] - after[0];
  const lines = [
    `platform        ${process.platform}${process.env.HEADLESS ? " (headless)" : " (with window)"}`,
    `at rest         ${baseline.toFixed(1)} MB`,
    ...after.map((mb, i) => `after round ${i + 1}   ${mb.toFixed(1)} MB  (${PER_ROUND} torrents added and removed)`),
    `peak            ${peak.toFixed(1)} MB`,
    `rounds 2-${ROUNDS} added ${growth.toFixed(1)} MB (allowed: ${LEAK_MB} MB)`,
  ];
  console.log(lines.join("\n"));
  writeFileSync("memory/report.txt", lines.join("\n") + "\n");
  if (!(growth < LEAK_MB)) {
    console.log("FAIL memory kept growing over identical rounds - a leak");
    failed = true;
  } else {
    console.log("ok   memory levels off over identical rounds");
  }
} catch (err) {
  console.log(`FAIL ${err.message}`);
  failed = true;
} finally {
  clearInterval(sampler);
  writeFileSync("memory/samples.csv", "seconds,phase,mb\n" + samples.map((s) => s.join(",")).join("\n") + "\n");
  app.kill();
  // Gone before the next step starts another copy on the same profile.
  await Promise.race([new Promise((r) => app.once("exit", r)), sleep(30000)]);
}
process.exit(failed ? 1 : 0);
