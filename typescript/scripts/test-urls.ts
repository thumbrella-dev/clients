/**
 * test-urls.ts - regression checks for URL identity and batch fan-out.
 *
 *   npm run test
 *
 * The server echoes the URL it was given in Result.url, so a client can match
 * an answer to a request by string equality.  Two signed variants of one
 * object stay two distinct results. The top-level result key, not media, is
 * used as cache identity.
 */

import assert from "node:assert/strict";
import {
  Client,
  MemoryCache,
  Media,
  Result,
  Source,
  Status,
  mediaFromCaches,
  putAllCaches,
  removeFromCaches,
  createMemoryCache,
} from "../src/index.js";
import type { ClientCache } from "../src/index.js";

type Item = { url: string };

function mockStream(build: (item: Item, i: number) => Record<string, unknown>[]) {
  return async (input: string | URL | Request, init?: RequestInit): Promise<Response> => {
    assert.match(String(input), /\/batch$/);
    const { items } = JSON.parse(String(init?.body)) as { items: Item[] };
    const lines = items.flatMap((item, i) =>
      build(item, i).map((r) => JSON.stringify(r)),
    );
    return new Response(lines.join("\n"), {
      headers: { "Content-Type": "application/x-ndjson" },
    });
  };
}

const originalFetch = globalThis.fetch;

async function testCanonicalCacheKeys(): Promise<void> {
  const a = "https://CDN.Example.com/path/File.JPG?X-Amz-Signature=aaa#frag";
  const b = "https://cdn.example.com/path/File.JPG?X-Amz-Signature=bbb";
  let calls = 0;
  const seen: { url: string; cache?: string }[] = [];

  globalThis.fetch = async (_input, init) => {
    calls++;
    const { items } = JSON.parse(String(init?.body)) as {
      items: { url: string; cache?: string }[];
    };
    seen.push(...items);
    const lines = items.map((item) => JSON.stringify({
      url: item.url,
      status: Status.SUCCESS,
      media: { url: "https://cdn.example.com/path/File.JPG", cache: "1:tok" },
    }));
    return new Response(lines.join("\n"));
  };

  const cache = new MemoryCache();
  const client = new Client({ connect: "https://server.test/api", caches: [cache] });
  await client.batch([a]);
  const [second] = await client.batch([b]);

  assert.equal(calls, 2, "the second variant revalidates instead of refetching blindly");
  assert.equal(seen[0]?.url, a, "the full signed URL is sent on the wire");
  assert.equal(seen[1]?.cache, "1:tok", "the canonical cache entry supplies the token");
  assert.equal(second.url, b, "the result keeps the requested URL");
  assert.ok(await mediaFromCaches([cache], a), "the first variant is cached");
  assert.ok(
    await mediaFromCaches([cache], b),
    "the second variant resolves to the same cache entry",
  );
  assert.equal(cache.size, 1, "signed variants share one entry");
}

async function testRemoveFromCaches(): Promise<void> {
  const a = "https://CDN.Example.com/path/File.JPG?X-Amz-Signature=aaa";
  const b = "https://cdn.example.com/path/File.JPG?X-Amz-Signature=bbb";
  const cache = new MemoryCache();

  await putAllCaches([cache], a, new Media({ url: a, cache: "1:tok" }));
  assert.equal(cache.size, 1);

  await removeFromCaches([cache], b);
  assert.equal(
    cache.size,
    0,
    "removing a signed variant removes the canonical entry",
  );
}

async function testExactEcho(): Promise<void> {
  const requested = "https://media.test/clip.mp4?X-Amz-Signature=abc123&X-Amz-Expires=900";
  globalThis.fetch = mockStream((item) => [
    { url: item.url, status: Status.INTERMEDIATE, media: { url: item.url } },
    { url: item.url, status: Status.SUCCESS, media: { url: item.url } },
  ]);

  const client = new Client({ connect: "https://server.test/api", caches: [] });
  const [batch] = await client.batch([requested]);
  assert.equal(batch.url, requested, "batch() reports the requested URL");
  assert.equal(batch.status, Status.SUCCESS);
  assert.ok(batch.media, "the result carries media");

  const streamed: Result[] = [];
  for await (const r of client.stream([requested])) streamed.push(r);
  assert.deepEqual(
    streamed.map((r) => [r.status, r.url]),
    [[Status.INTERMEDIATE, requested], [Status.SUCCESS, requested]],
    "stream() reports the requested URL on every line",
  );
}

async function testDistinctVariants(): Promise<void> {
  const a = "https://media.test/clip.mp4?X-Amz-Signature=aaa";
  const b = "https://media.test/clip.mp4?X-Amz-Signature=bbb";
  globalThis.fetch = mockStream((item) => [
    { url: item.url, status: Status.SUCCESS, media: { url: item.url } },
  ]);

  const client = new Client({ connect: "https://server.test/api", caches: [] });
  const results = await client.batch([a, b]);
  assert.deepEqual(results.map((r) => r.url), [a, b], "each answer keeps its own URL");
  assert.deepEqual(results.map((r) => r.status), [Status.SUCCESS, Status.SUCCESS]);
}

async function testRevalidation(): Promise<void> {
  const requested = "https://media.test/report.pdf?X-Amz-Signature=sig";
  let calls = 0;
  const seen: Record<string, unknown>[] = [];
  globalThis.fetch = async (_input, init) => {
    calls++;
    const { items } = JSON.parse(String(init?.body)) as { items: Record<string, unknown>[] };
    seen.push(...items);
    const lines = items.map((item) => JSON.stringify({
      url: item.url,
      status: Status.SUCCESS,
      // epoch 1 = origin supplied no Cache-Control (R2, plain static hosts)
      media: { url: item.url, cache: "1:tok" },
    }));
    return new Response(lines.join("\n"));
  };

  const client = new Client({ connect: "https://server.test/api" });
  await client.batch([requested]);
  const [revalidated] = await client.batch([requested]);
  assert.equal(calls, 2, "an origin with no lifetime is revalidated every time");
  assert.equal(seen.at(-1)?.cache, "1:tok", "the cache token is offered for revalidation");
  assert.equal(revalidated.status, Status.SUCCESS);
  assert.equal(revalidated.url, requested, "revalidation reports the requested URL");
}

async function testFailuresAreNotCachedFresh(): Promise<void> {
  const requested = "https://media.test/broken.bin?X-Amz-Signature=sig";
  let calls = 0;
  globalThis.fetch = async (_input, init) => {
    calls++;
    const { items } = JSON.parse(String(init?.body)) as { items: Record<string, unknown>[] };
    const lines = items.map((item) => JSON.stringify({
      url: item.url,
      status: Status.FAILED,
      media: { url: item.url, cache: "1:tok" },
    }));
    return new Response(lines.join("\n"));
  };

  const client = new Client({ connect: "https://server.test/api" });
  await client.batch([requested]);
  await client.batch([requested]);
  assert.equal(calls, 2, "a failed result is retried on the next request");
}

async function testIntermediateDoesNotWinCache(): Promise<void> {
  const requested = "https://media.test/pic.svg?X-Amz-Signature=abc";
  const canonical = "https://media.test/pic.svg";
  let calls = 0;

  globalThis.fetch = async (_input, init) => {
    calls++;
    const { items } = JSON.parse(String(init?.body)) as {
      items: { url: string; cache?: string }[];
    };
    // First request streams an intermediate placeholder and then the real
    // render.  The server reports the final media under the canonical URL, but
    // the result URL stays the signed one the client asked for.
    const lines = calls === 1
      ? [
          {
            url: requested,
            status: Status.INTERMEDIATE,
            media: {
              url: requested,
              placeholder: "vector",
              cache: "1:tok",
              thumbnail: "QUJD",
            },
          },
          {
            url: requested,
            status: Status.SUCCESS,
            source: Source.RENDER,
            media: {
              url: canonical,
              placeholder: "",
              cache: "1:tok",
              thumbnail: "REVGRw==",
            },
          },
        ]
      : [
          {
            url: items[0]!.url,
            status: Status.SUCCESS,
            source: Source.NOT_MODIFIED,
          },
        ];
    return new Response(lines.map((l) => JSON.stringify(l)).join("\n"));
  };

  const cache = new MemoryCache();
  const client = new Client({ connect: "https://server.test/api", caches: [cache] });

  // Consume the stream one result at a time so the cache can be inspected after
  // the intermediate frame and before the final one.
  const iter = client.stream([requested]);
  const step = await iter.next();
  assert.equal(step.value?.status, Status.INTERMEDIATE);
  assert.equal(
    await mediaFromCaches([cache], requested),
    undefined,
    "an intermediate placeholder must not seed the cache",
  );

  const last = await iter.next();
  assert.equal(last.value?.status, Status.SUCCESS);
  assert.equal(last.value?.url, requested, "the result keeps the requested URL");
  assert.equal("url" in (last.value?.media ?? {}), false, "media no longer carries a URL");
  assert.equal(last.value?.media?.placeholder, "", "the final result is not a placeholder");
  await iter.return?.(undefined);

  const cached = await mediaFromCaches([cache], requested);
  assert.ok(cached, "the final result is cached under the requested URL");
  assert.equal(cached.placeholder, "", "the final result replaces the intermediate");
  assert.equal(cached.thumbnail.length, 4, "the final thumbnail is the one kept");

  const [revalidated] = await client.batch([requested]);
  assert.equal(revalidated.status, Status.SUCCESS);
  assert.equal(revalidated.media?.placeholder, "", "not_modified reuses the final media");
  assert.equal(
    revalidated.media?.thumbnail.length,
    4,
    "revalidation must not resurrect the intermediate placeholder",
  );
}

async function testStreamWithoutDeadline(): Promise<void> {
  const url = "https://media.test/stream";
  globalThis.fetch = async (_input, init) => {
    assert.equal(init?.signal, undefined, "stream requests have no client-imposed deadline");
    return new Response('malformed\nnull\n{}\n' + JSON.stringify({
      url, status: Status.SUCCESS, media: { thumbnail: "AQID" },
    }));
  };
  const client = new Client({ connect: "https://server.test", caches: [] });
  const [result] = await client.batch([url]);
  assert.equal(result.status, Status.SUCCESS, "malformed lines do not prevent a valid result");
}

function revalidationCaches(): ClientCache[][] {
  return [
    [new MemoryCache()],
    [createMemoryCache()],
    [new MemoryCache(), createMemoryCache()],
  ];
}

function cachedMedia(url: string): Media {
  return new Media({
    url: url.split("?")[0],
    cache: "1:old",
    thumbnail: "QUJD",
    placeholder: "vector",
    mime: "image/svg+xml",
    kind: "image",
    extension: "svg",
    file_size: 1234,
    properties: { width: 640, height: 480 },
  });
}

async function testNotModifiedRenewsOnlyCacheToken(): Promise<void> {
  const url = "https://media.test/renew.svg?signature=first";
  const renewed = `${(Math.floor(Date.now() / 1000) + 3600).toString(16)}:new`;
  for (const caches of revalidationCaches()) {
    const original = cachedMedia(url);
    await putAllCaches(caches, url, original);
    let calls = 0;
    globalThis.fetch = mockStream((item) => {
      calls++;
      return [{
        url: item.url, status: Status.SUCCESS, source: Source.NOT_MODIFIED,
        media: {
          cache: renewed, placeholder: "", thumbnail: "",
          mime: "", kind: "unknown", extension: "", file_size: 0, properties: {},
        },
      }];
    });
    const client = new Client({ connect: "https://server.test", caches });
    const [result] = await client.batch([url]);
    assert.ok(result.media);
    assert.equal(result.media.cache, renewed, "304 must adopt the server's new token");
    assert.equal(result.media.isFresh(), true);
    assert.deepEqual(result.media.thumbnail.bytes, new Uint8Array([65, 66, 67]));
    for (const key of ["placeholder", "mime", "kind", "extension", "fileSize", "properties"] as const) {
      assert.deepEqual(result.media[key], original[key], `304 must preserve cached ${key}`);
    }
    if (caches[0] instanceof MemoryCache) {
      assert.equal(result.media, original, "memory media is updated by reference");
    }
    for (const cache of caches) {
      const stored = await mediaFromCaches([cache], url);
      assert.equal(stored?.cache, renewed, "each backend must persist the renewed token");
      assert.equal(stored?.placeholder, "vector");
      assert.deepEqual(stored?.thumbnail.bytes, new Uint8Array([65, 66, 67]));
    }
    const variant = "https://media.test/renew.svg?signature=second";
    const [batchHit] = await client.batch([variant]);
    assert.equal(batchHit.source, Source.CACHE);
    for await (const streamHit of client.stream([url])) {
      assert.equal(streamHit.source, Source.CACHE);
      assert.equal(streamHit.media?.cache, renewed);
    }
    assert.equal(calls, 1, "renewed entries must avoid subsequent batch and stream requests");
  }
}

async function testNotModifiedMissingAndEmptyTokens(): Promise<void> {
  const url = "https://media.test/policy.svg?signature=signed";
  for (const serverMedia of [undefined, {}, { mime: "" }, { cache: "" }]) {
    for (const caches of revalidationCaches()) {
      const original = cachedMedia(url);
      await putAllCaches(caches, url, original);
      globalThis.fetch = mockStream((item) => [{
        url: item.url, status: Status.SUCCESS, source: Source.NOT_MODIFIED,
        ...(serverMedia === undefined ? {} : { media: serverMedia }),
      }]);
      const client = new Client({ connect: "https://server.test", caches });
      const [result] = await client.batch([url]);
      assert.ok(result.media);
      assert.equal(result.media.placeholder, "vector", "cached placeholder stays with its bytes");
      assert.deepEqual(result.media.thumbnail.bytes, new Uint8Array([65, 66, 67]));
      const uncacheable = "cache" in (serverMedia ?? {});
      assert.equal(result.media.cache, uncacheable ? "" : "1:old");
      assert.equal(result.media.isFresh(), false);
      for (const cache of caches) {
        const stored = await mediaFromCaches([cache], url);
        if (uncacheable) {
          assert.equal(stored, undefined, "empty renewed token must evict every backend");
        } else {
          assert.equal(stored?.cache, "1:old", "absent token must preserve the cached token");
        }
      }
    }
  }
}

async function testNotModifiedWithoutCachedMedia(): Promise<void> {
  const url = "https://media.test/missing.svg";
  for (const serverMedia of [undefined, { cache: "1:server" }]) {
    for (const caches of revalidationCaches()) {
      globalThis.fetch = mockStream((item) => [{
        url: item.url, status: Status.SUCCESS, source: Source.NOT_MODIFIED,
        ...(serverMedia === undefined ? {} : { media: serverMedia }),
      }]);
      const client = new Client({ connect: "https://server.test", caches });
      const [result] = await client.batch([url]);
      assert.equal(result.source, Source.NOT_MODIFIED);
      assert.deepEqual(result.raw.media, serverMedia, "missing cached media leaves response unchanged");
      if (serverMedia === undefined) assert.equal(result.media, null);
      else assert.equal(result.media?.cache, serverMedia.cache);
      assert.equal(await mediaFromCaches(caches, url), undefined, "304 must not fabricate a cache entry");
    }
  }
}

async function testStreamCacheFailure(): Promise<void> {
  const url = "https://media.test/cache-failure";
  for (const ending of ["\n", ""]) {
    globalThis.fetch = async () => new Response(JSON.stringify({
      url, status: Status.SUCCESS, media: { thumbnail: "AQID" },
    }) + ending);
    const client = new Client({
      connect: "https://cache-failure.test",
      caches: [{
        get: () => undefined,
        set: () => { throw new Error("backend write failed"); },
        reset: () => {},
      }],
    });
    const results: Result[] = [];
    for await (const result of client.stream([url])) results.push(result);
    assert.equal(results.length, 1, "cache errors must not discard a terminal result");
    assert.equal(results[0].url, url);
    assert.equal(results[0].status, Status.UNAVAILABLE);
    assert.match(results[0].message ?? "", /backend write failed/);
  }
}

async function testRequestKeys(): Promise<void> {
  const url = "https://media.test/avatar.png?X-Amz-Signature=one";
  const canonical = "https://media.test/avatar.png";
  const fresh = `${(Math.floor(Date.now() / 1000) + 3600).toString(16)}:tok`;
  const calls: { items: Record<string, unknown>[] }[] = [];

  globalThis.fetch = async (_input, init) => {
    const { items } = JSON.parse(String(init?.body)) as { items: Record<string, unknown>[] };
    calls.push({ items });
    const lines = items.map((item) => JSON.stringify({
      key: item.key ?? canonical,
      url: item.url,
      status: Status.SUCCESS,
      media: { url: canonical, cache: fresh },
    }));
    return new Response(lines.join("\n"));
  };

  const cache = new MemoryCache();
  const client = new Client({ connect: "https://server.test/api", caches: [cache] });
  const results = await client.batch([
    { url, key: "avatar/1" },
    { url, key: "avatar/2" },
    url,
  ]);

  assert.deepEqual(
    results.map((r) => r.key),
    ["avatar/1", "avatar/2", canonical],
    "results echo the caller key or canonical URL",
  );
  assert.deepEqual(
    calls[0]?.items.map((item) => item.key),
    ["avatar/1", "avatar/2", undefined],
    "caller keys are sent on the wire",
  );
  assert.equal(cache.size, 3, "the same URL caches independently per key");
  assert.ok(await mediaFromCaches([cache], url, "avatar/1"));
  assert.ok(await mediaFromCaches([cache], url, "avatar/2"));

  const [again] = await client.batch([{ url, key: "avatar/1" }]);
  assert.equal(again.key, "avatar/1");
  assert.equal(again.status, Status.SUCCESS);
  assert.equal(calls.length, 1, "keyed entries are fresh cache hits");
}

async function testRequestExtrasPassThrough(): Promise<void> {
  const url = "https://media.test/a.png";
  let seen: Record<string, unknown>[] = [];
  globalThis.fetch = async (_input, init) => {
    const { items } = JSON.parse(String(init?.body)) as { items: Record<string, unknown>[] };
    seen = items;
    return new Response(items.map((item) => JSON.stringify({
      key: item.key ?? url,
      url: item.url,
      status: Status.SUCCESS,
      media: { url },
    })).join("\n"));
  };
  const client = new Client({ connect: "https://server.test/api", caches: [] });
  await client.batch([{ url, key: "k", futureOption: 7, nested: { a: 1 } }]);
  assert.deepEqual(
    seen,
    [{ url, key: "k", futureOption: 7, nested: { a: 1 } }],
    "unknown per-request fields are forwarded to the server",
  );
}

function testResultStatusHelpers(): void {
  for (const [status, expected] of [
    [Status.SUCCESS, true],
    [Status.INTERMEDIATE, true],
    [Status.FAILED, false],
    [Status.OVERLOADED, false],
  ] as const) {
    const result = new Result({ url: "https://media.test/x", status });
    assert.equal(result.isSuccess(), expected, status);
    assert.equal("isFresh" in result, false);
  }
}

async function testVerifyUsesCheck(): Promise<void> {
  globalThis.fetch = async (input) => {
    assert.equal(String(input), "https://server.test/check");
    return new Response(JSON.stringify({ status: "ok", thumbrella: 2 }));
  };
  await new Client({ connect: "https://server.test", caches: [] }).verify();
}

async function main(): Promise<void> {
  try {
    await testRemoveFromCaches();
    testResultStatusHelpers();
    await testVerifyUsesCheck();
    await testExactEcho();
    await testDistinctVariants();
    await testRevalidation();
    await testCanonicalCacheKeys();
    await testRequestKeys();
    await testRequestExtrasPassThrough();
    await testFailuresAreNotCachedFresh();
    await testIntermediateDoesNotWinCache();
    await testNotModifiedRenewsOnlyCacheToken();
    await testNotModifiedMissingAndEmptyTokens();
    await testNotModifiedWithoutCachedMedia();
    await testStreamWithoutDeadline();
    await testStreamCacheFailure();
    console.log("URL identity, revalidation and streaming passed");
  } finally {
    globalThis.fetch = originalFetch;
  }
}

main().catch((err) => {
  console.error(err);
  process.exit(1);
});
