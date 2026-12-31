import assert from "node:assert/strict";
import { mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { Client, MemoryCache, Media, Source, Status, UploadSource, putAllCaches } from "../src/index.js";
import type { UploadReader } from "../src/index.js";

type Listener = (event: { data?: unknown; code?: number }) => void;

class FakeSocket {
  static instances: FakeSocket[] = [];
  readyState = 0;
  sent: unknown[] = [];
  private listeners = new Map<string, Listener[]>();

  constructor(readonly url: string, readonly protocols: string[] = []) {
    FakeSocket.instances.push(this);
    queueMicrotask(() => {
      this.readyState = 1;
      this.emit("open");
    });
  }

  addEventListener(type: string, listener: Listener): void {
    this.listeners.set(type, [...(this.listeners.get(type) ?? []), listener]);
  }

  send(value: unknown): void {
    this.sent.push(value);
    if (typeof value === "string") {
      const message = JSON.parse(value);
      if (message.type === "start") {
        queueMicrotask(() => this.message({
          type: "ready", url: `https://server.test/upload/token-${FakeSocket.instances.indexOf(this)}/media.png`, ttl: 10,
        }));
      }
    }
  }

  close(): void {
    this.readyState = 3;
    queueMicrotask(() => this.emit("close", { code: 1000 }));
  }

  message(value: Record<string, unknown>): void {
    this.emit("message", { data: JSON.stringify(value) });
  }

  private emit(type: string, event: { data?: unknown; code?: number } = {}): void {
    for (const listener of this.listeners.get(type) ?? []) listener(event);
  }
}

async function until(check: () => boolean): Promise<void> {
  for (let i = 0; i < 100; i++) {
    if (check()) return;
    await new Promise((resolve) => setTimeout(resolve, 1));
  }
  assert.fail("condition was not reached");
}

const originalSocket = globalThis.WebSocket;
const originalFetch = globalThis.fetch;
globalThis.WebSocket = FakeSocket as unknown as typeof WebSocket;

async function main(): Promise<void> {
  const data = new Uint8Array(70_000);
  for (let i = 0; i < data.length; i++) data[i] = i % 251;
  const reader: UploadReader = {
    size: data.length,
    filename: "local.png",
    mime: "image/png",
    read(offset, length) { return data.slice(offset, offset + length); },
  };

  let client = new Client({ connect: "https://server.test,secret", caches: [] });
  const standalone = await client.upload(new UploadSource(reader, { etag: "v1", modified: 1_700_000_000 }));
  assert.equal(standalone.url, "https://server.test/upload/token-0/media.png");
  assert.equal(standalone.ttl, 10);
  assert.equal(standalone.bytesSent, 0);
  const first = FakeSocket.instances[0];
  assert.equal(first.url, "wss://server.test/upload");
  assert.deepEqual(first.protocols, ["thumbrella.handshake.c2VjcmV0"]);
  assert.deepEqual(JSON.parse(first.sent[0] as string), {
    type: "start", size: data.length, filename: "local.png", mime: "image/png", etag: "v1", modified: 1_700_000_000,
  });
  first.message({ type: "range", id: 1, offset: 4096, length: 65_536 });
  await until(() => first.sent.filter((v) => v instanceof ArrayBuffer).length === 4);
  const chunks = first.sent.filter((v): v is ArrayBuffer => v instanceof ArrayBuffer);
  assert.deepEqual(new Uint8Array(Buffer.concat(chunks.map((b) => Buffer.from(b)))), data.slice(4096, 4096 + 65_536));
  assert.equal(standalone.bytesSent, 65_536);
  standalone.close();
  await standalone.closed;

  const cloud = new Client({ connect: "https://server.test,tbr_s_cloud_test", caches: [] });
  const cloudSession = await cloud.upload(reader);
  assert.deepEqual(FakeSocket.instances.at(-1)!.protocols, ["thumbrella.authorization.dGJyX3NfY2xvdWRfdGVzdA"]);
  cloudSession.close();
  await cloudSession.closed;

  const cache = new MemoryCache();
  const fresh = `${(Math.floor(Date.now() / 1000) + 3600).toString(16)}:cached`;
  await putAllCaches([cache], "", new Media({ cache: fresh, thumbnail: "AQID" }), "stable");
  client = new Client({ connect: "https://server.test", caches: [cache] });
  const before = FakeSocket.instances.length;
  const cached = await client.thumb({ upload: new UploadSource(reader), key: "stable" });
  assert.equal(cached.source, Source.CACHE);
  assert.equal(FakeSocket.instances.length, before, "fresh keyed upload should not open a socket");

  let wire: Record<string, unknown>[] = [];
  globalThis.fetch = async (_input, init) => {
    wire = JSON.parse(String(init?.body)).items;
    const socket = FakeSocket.instances.at(-1)!;
    socket.message({ type: "range", id: 2, offset: 0, length: 3 });
    await until(() => socket.sent.some((v) => v instanceof ArrayBuffer));
    return new Response(JSON.stringify({
      key: "stable-file", url: wire[0].url, status: Status.SUCCESS, media: { cache: "1:token", thumbnail: "AQID" },
    }));
  };
  client = new Client({ connect: "https://server.test", caches: [] });
  const result = await client.thumb({ upload: { source: reader, filename: "custom.png" }, key: "stable-file" });
  assert.equal(result.status, Status.SUCCESS);
  assert.equal(result.url, wire[0].url);
  assert.equal(wire[0].key, "stable-file");
  assert.equal("upload" in wire[0], false);
  assert.deepEqual(Object.keys(wire[0]).sort(), ["key", "url"]);
  assert.deepEqual(new Uint8Array(FakeSocket.instances.at(-1)!.sent.find((v) => v instanceof ArrayBuffer) as ArrayBuffer), data.slice(0, 3));

  const directory = await mkdtemp(join(tmpdir(), "thumbrella-upload-"));
  try {
    const path = join(directory, "file.png");
    await writeFile(path, data.slice(0, 5));
    const fileSession = await client.upload(path);
    const fileSocket = FakeSocket.instances.at(-1)!;
    const start = JSON.parse(fileSocket.sent[0] as string);
    assert.equal(start.filename, "file.png");
    assert.equal(start.size, 5);
    assert.equal(typeof start.modified, "number");
    fileSocket.message({ type: "range", id: 3, offset: 2, length: 3 });
    await until(() => fileSocket.sent.some((v) => v instanceof ArrayBuffer));
    assert.deepEqual(new Uint8Array(fileSocket.sent.find((v) => v instanceof ArrayBuffer) as ArrayBuffer), data.slice(2, 5));
    fileSession.close();
    await fileSession.closed;
  } finally {
    await rm(directory, { recursive: true, force: true });
  }

  const failing = await client.upload({ size: 2, read: () => { throw new Error("disk failed"); } });
  const failureSocket = FakeSocket.instances.at(-1)!;
  failureSocket.message({ type: "range", id: 4, offset: 0, length: 2 });
  await assert.rejects(failing.closed, /disk failed/);
  assert.equal(failing.error?.message, "disk failed");
  assert.equal(failing.bytesSent, 0);
  assert.deepEqual(JSON.parse(failureSocket.sent.find((v) => typeof v === "string" && v.includes('"type":"error"')) as string), {
    type: "error", id: 4, message: "disk failed",
  });
}

try {
  await main();
  console.log("upload tests passed");
} finally {
  globalThis.WebSocket = originalSocket;
  globalThis.fetch = originalFetch;
}
