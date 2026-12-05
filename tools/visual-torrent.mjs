// A small multi-file .torrent for the Visual check scripts (visual-web.mjs,
// visual-memory.mjs): its bytes, its info hash, and a copy on disk.

import { createHash } from "node:crypto";
import { writeFileSync } from "node:fs";
import { join } from "node:path";
import { tmpdir } from "node:os";

function bencode(v) {
  if (typeof v === "number") return Buffer.from(`i${v}e`);
  if (Buffer.isBuffer(v)) return Buffer.concat([Buffer.from(`${v.length}:`), v]);
  if (typeof v === "string") return bencode(Buffer.from(v));
  if (Array.isArray(v)) return Buffer.concat([Buffer.from("l"), ...v.map(bencode), Buffer.from("e")]);
  const keys = Object.keys(v).sort();
  return Buffer.concat([Buffer.from("d"), ...keys.flatMap((k) => [bencode(k), bencode(v[k])]), Buffer.from("e")]);
}

/// Three files under `name`; a different name is a different torrent.
export function makeTorrent(name) {
  const files = [["a.bin", 40000, 1], ["sub/b.bin", 70001, 2], ["sub/c.bin", 5, 3]]
    .map(([path, len, seed]) => ({
      path,
      data: Buffer.from(Array.from({ length: len }, (_, i) => (i * 31 + seed) & 0xff)),
    }));
  const all = Buffer.concat(files.map((f) => f.data));
  const pieceLen = 16384;
  const pieces = [];
  for (let at = 0; at < all.length; at += pieceLen) {
    pieces.push(createHash("sha1").update(all.subarray(at, at + pieceLen)).digest());
  }
  const info = {
    name,
    "piece length": pieceLen,
    pieces: Buffer.concat(pieces),
    files: files.map((f) => ({ length: f.data.length, path: f.path.split("/") })),
  };
  const bytes = bencode({ info });
  const path = join(tmpdir(), `${name}.torrent`);
  writeFileSync(path, bytes);
  return { bytes, path, hash: createHash("sha1").update(bencode(info)).digest("hex") };
}
