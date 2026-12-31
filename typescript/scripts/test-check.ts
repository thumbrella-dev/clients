import assert from "node:assert/strict";
import { pathToFileURL } from "node:url";
import { parseCheckArgs, uploadInput } from "./check.js";
import type { UploadReader } from "../src/index.js";

const originalFetch = globalThis.fetch;

try {
  assert.deepEqual(parseCheckArgs(["--upload", "--uncached", "photo.png", "https://example.test/a"]), {
    help: false, uncached: true, upload: true, inputs: ["photo.png", "https://example.test/a"],
  });
  assert.equal(parseCheckArgs(["--help"]).help, true);
  assert.throws(() => parseCheckArgs(["--unknown"]), /unknown option/);
  assert.equal(await uploadInput("photo.png"), "photo.png");
  assert.equal(await uploadInput(pathToFileURL("/tmp/photo with spaces.png").href), "/tmp/photo with spaces.png");

  const calls: { method: string; range: string | null }[] = [];
  globalThis.fetch = async (_input, init) => {
    const headers = new Headers(init?.headers);
    calls.push({ method: init?.method ?? "GET", range: headers.get("range") });
    if (init?.method === "HEAD") return new Response(null, {
      headers: { "content-length": "5", "content-type": "image/png", etag: '"v1"', "last-modified": "Tue, 14 Nov 2023 22:13:20 GMT" },
    });
    assert.equal(headers.get("range"), "bytes=1-3");
    return new Response(new Uint8Array([1, 2, 3]), {
      status: 206, headers: { "content-range": "bytes 1-3/5" },
    });
  };
  const reader = await uploadInput("https://example.test/photo.png?signature=x") as UploadReader;
  assert.equal(reader.size, 5);
  assert.equal(reader.filename, "photo.png");
  assert.equal(reader.mime, "image/png");
  assert.equal(reader.etag, '"v1"');
  assert.equal(reader.modified, "Tue, 14 Nov 2023 22:13:20 GMT");
  assert.deepEqual(await reader.read(1, 3), new Uint8Array([1, 2, 3]));
  assert.deepEqual(calls, [{ method: "HEAD", range: null }, { method: "GET", range: "bytes=1-3" }]);

  globalThis.fetch = async (_input, init) => {
    if (init?.method === "HEAD") return new Response(null, { status: 405 });
    return new Response(new Uint8Array([9]), { status: 206, headers: { "content-range": "bytes 0-0/8" } });
  };
  const probed = await uploadInput("https://example.test/unknown") as UploadReader;
  assert.equal(probed.size, 8);

  globalThis.fetch = async (_input, init) => init?.method === "HEAD"
    ? new Response(null, { headers: { "content-length": "5" } })
    : new Response("ignored range");
  const ignored = await uploadInput("https://example.test/ignored") as UploadReader;
  await assert.rejects(async () => ignored.read(0, 1), /ignored range request/);
  console.log("check upload argument tests passed");
} finally {
  globalThis.fetch = originalFetch;
}
