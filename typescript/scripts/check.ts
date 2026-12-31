/**
 * check.ts - pretty-print Thumbrella results for URLs or local uploads.
 *
 * Usage:
 *   npx tsx scripts/check.ts [--uncached] [--upload] <url-or-path> [...]
 */

import { resolve } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import { Client, Result } from "../src/index.js";
import type { ThumbRequest, UploadInput, UploadReader } from "../src/index.js";

//  ANSI helpers (zero dependencies)

const B = "\x1b[1m";
const U = "\x1b[4m";
const R = "\x1b[0m";
const NUL = "\u2205";

function bold(s: string): string {
  const tty = process.stdout.isTTY;
  return tty ? `${B}${s}${R}` : s;
}

function uline(s: string): string {
  const tty = process.stdout.isTTY;
  return tty ? `${U}${s}${R}` : s;
}

function bnul(s: string): string {
  return bold(s || NUL);
}

//  Format helpers

function fmtBytes(n: number): string {
  if (n < 1024) return `${n} B`;
  if (n < 1024 * 1024) return `${(n / 1024).toFixed(1)} KB`;
  return `${(n / (1024 * 1024)).toFixed(1)} MB`;
}

function fmtDuration(s: number): string {
  if (s < 0.001) return `${(s * 1_000_000).toFixed(0)} us`;
  if (s < 1) return `${(s * 1000).toFixed(1)} ms`;
  return `${s.toFixed(2)} s`;
}

function fmtAge(secs: number): string {
  if (secs <= 0) return "expired";
  if (secs < 60) return `(${Math.round(secs)} seconds)`;
  if (secs < 3600) return `(${Math.round(secs / 60)} minutes)`;
  if (secs < 86400) return `(${Math.round(secs / 3600)} hours)`;
  return `(${Math.round(secs / 86400)} days)`;
}

/** Render `key=bold(value)` - empty values show the null symbol. */
function kv(key: string, value: string): string {
  return `${key}=${bnul(value)}`;
}

/**
 * Parse the cache token "<hex_epoch>:..." and return human-readable freshness.
 * Returns null if the cache string is empty or unparseable.
 */
function parseCache(cache: string): string | null {
  if (!cache) return null;
  const colon = cache.indexOf(":");
  if (colon < 0) return null;
  const epoch = parseInt(cache.slice(0, colon), 16);
  if (isNaN(epoch) || epoch <= 0) return null;
  const remaining = epoch - Date.now() / 1000;
  return fmtAge(remaining);
}

//  Print

function printResult(r: Result): void {
  console.log(uline(r.url));

  // Top-level result fields
  const resultLine = [
    kv("status", r.status),
    r.source ? kv("source", r.source) : null,
    kv("duration", fmtDuration(r.duration)),
    kv("download_size", fmtBytes(r.downloadSize)),
  ].filter(Boolean).join("  ");
  console.log(`  ${resultLine}`);

  const parts = [
    r.httpStatus != null ? kv("http_status", String(r.httpStatus)) : null,
    r.message !== null ? kv("message", r.message) : null,
    r.pin !== null || r.message === null ? kv("pin", r.pin ?? "") : null,
  ].filter(Boolean).join("  ");
  console.log(`  ${parts}`);

  const m = r.media;
  if (m) {
    const mediaLine = [
      kv("kind", m.kind),
      kv("extension", m.extension),
      kv("mime", m.mime),
      kv("file_size", fmtBytes(m.fileSize)),
      kv("placeholder", m.placeholder),
    ].join("  ");
    console.log(`  ${mediaLine}`);

    const props = m.properties;
    if (props && Object.keys(props).length > 0) {
      const propEntries = Object.entries(props)
        .map(([k, v]) => kv(k, JSON.stringify(v)))
        .join("  ");
      console.log(`  ${bold("properties:")} ${propEntries}`);
    }

    const thumbStr = kv("thumbnail", fmtBytes(m.thumbnail.length));
    const cacheStr = kv("cache", m.cache);
    const age = parseCache(m.cache);
    const cacheExtra = age ? `  ${age}` : "";
    console.log(`  ${thumbStr}  ${cacheStr}${cacheExtra}`);
  } else {
    console.log(`  ${kv("media", "")}`);
  }

  console.log();
}

const USAGE = "usage: npx tsx scripts/check.ts [--uncached] [--upload] <url-or-path> [url-or-path ...]";

export function parseCheckArgs(args: readonly string[]): { help: boolean; uncached: boolean; upload: boolean; inputs: string[] } {
  let uncached = false;
  let upload = false;
  const inputs: string[] = [];

  for (const arg of args) {
    if (arg === "--uncached") {
      uncached = true;
    } else if (arg === "--upload") {
      upload = true;
    } else if (arg === "--help" || arg === "-h") {
      return { help: true, uncached, upload, inputs };
    } else if (arg.startsWith("-") && arg !== "-") {
      throw new Error(`unknown option: ${arg}`);
    } else {
      inputs.push(arg);
    }
  }

  return { help: false, uncached, upload, inputs };
}

export async function uploadInput(value: string): Promise<UploadInput> {
  if (value.startsWith("file://")) return fileURLToPath(value);
  if (!/^https?:\/\//i.test(value)) return value;

  const url = new URL(value);
  const head = await fetch(url, { method: "HEAD" });
  const headSize = head.headers.get("content-length");
  let size = head.ok && headSize !== null ? Number(headSize) : NaN;
  let headers = head.headers;
  if (!Number.isSafeInteger(size) || size < 0) {
    const probe = await fetch(url, { headers: { Range: "bytes=0-0" } });
    const range = /^bytes 0-0\/(\d+)$/.exec(probe.headers.get("content-range") ?? "");
    if (probe.status === 416 && probe.headers.get("content-range") === "bytes */0") {
      size = 0;
    } else if (probe.status !== 206 || !range) {
      throw new Error("upload URL must provide a size or support byte ranges");
    } else {
      size = Number(range[1]);
    }
    headers = probe.headers;
    await probe.body?.cancel();
  }
  if (!Number.isSafeInteger(size) || size < 0) throw new Error("upload URL has an invalid size");

  const segment = url.pathname.split("/").at(-1) ?? "";
  let filename = segment;
  try { filename = decodeURIComponent(segment); } catch { /* retain the URL-encoded name */ }
  const reader: UploadReader = {
    size,
    filename: filename || undefined,
    mime: headers.get("content-type") ?? head.headers.get("content-type") ?? undefined,
    etag: headers.get("etag") ?? head.headers.get("etag") ?? undefined,
    modified: headers.get("last-modified") ?? head.headers.get("last-modified") ?? undefined,
    async read(offset, length) {
      if (offset >= size || length === 0) return new Uint8Array();
      const end = Math.min(size, offset + length) - 1;
      const response = await fetch(url, { headers: { Range: `bytes=${offset}-${end}` } });
      if (response.status !== 206) throw new Error(`upload URL ignored range request (${response.status})`);
      const contentRange = response.headers.get("content-range");
      if (contentRange && contentRange !== `bytes ${offset}-${end}/${size}`) {
        throw new Error("upload URL returned an unexpected range");
      }
      const bytes = new Uint8Array(await response.arrayBuffer());
      if (bytes.length !== end - offset + 1) throw new Error("upload URL returned an incomplete range");
      return bytes;
    },
  };
  return reader;
}

async function main(): Promise<void> {
  const args = parseCheckArgs(process.argv.slice(2));
  if (args.help) {
    console.log(USAGE);
    console.log("  --uncached  bypass the cache for every request");
    console.log("  --upload    upload paths, file:// URLs, or HTTP(S) URLs via byte ranges");
    return;
  }
  if (args.inputs.length === 0) throw new Error(USAGE);

  const tbr = await new Client().verify();
  const requests: ThumbRequest[] = [];
  for (const input of args.inputs) {
    if (args.upload) {
      requests.push({ upload: await uploadInput(input), ...(args.uncached ? { cache: "uncached" } : {}) });
    } else if (args.uncached) {
      requests.push({ url: input, cache: "uncached" });
    } else {
      requests.push(input);
    }
  }

  const results = await tbr.batch(requests);
  for (const r of results) {
    printResult(r);
  }
}

if (process.argv[1] && pathToFileURL(resolve(process.argv[1])).href === import.meta.url) {
  main().catch((err) => {
    console.error(err.message);
    if (err.message === USAGE) {
      process.exitCode = 2;
    } else if (err.message.startsWith("unknown option:")) {
      console.error(USAGE);
      process.exitCode = 2;
    } else {
      process.exitCode = 1;
    }
  });
}
