import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { mkdtemp, rm, writeFile } from "node:fs/promises";
import { createServer } from "node:http";
import type { Server } from "node:http";
import { tmpdir } from "node:os";
import { join } from "node:path";

interface Socket {
  on(event: "message", listener: (data: Buffer, binary: boolean) => void): void;
  send(data: string): void;
  close(): void;
}

interface WebSocketServer {
  on(event: "connection", listener: (socket: Socket) => void): void;
  close(): void;
}

async function run(sendData: boolean, file: string): Promise<{ code: number | null; stdout: string; stderr: string }> {
  const server = createServer();
  const moduleName = "ws";
  const { WebSocketServer }: { WebSocketServer: new (options: { server: Server }) => WebSocketServer } = await import(moduleName);
  const sockets = new WebSocketServer({ server });
  let received: Buffer | undefined;
  sockets.on("connection", (socket) => {
    socket.on("message", (data, binary) => {
      if (binary) {
        received = data;
        socket.close();
        return;
      }
      const message = JSON.parse(data.toString());
      if (message.type !== "start") return;
      socket.send(JSON.stringify({ type: "ready", url: "http://127.0.0.1/upload/test/media.png", ttl: 10 }));
      if (sendData) socket.send(JSON.stringify({ type: "range", id: 1, offset: 0, length: 3 }));
      else setTimeout(() => socket.close(), 20);
    });
  });
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  const address = server.address();
  assert(address && typeof address !== "string");
  const child = spawn(process.execPath, [
    "--import", "tsx", "scripts/upload.ts", "--connect", `http://127.0.0.1:${address.port}`, file,
  ]);
  let stdout = "";
  let stderr = "";
  child.stdout.on("data", (data) => { stdout += data; });
  child.stderr.on("data", (data) => { stderr += data; });
  const code = await new Promise<number | null>((resolve, reject) => {
    child.once("error", reject);
    child.once("exit", resolve);
  });
  sockets.close();
  await new Promise<void>((resolve) => server.close(() => resolve()));
  if (sendData) assert.deepEqual(received, Buffer.from([1, 2, 3]));
  return { code, stdout, stderr };
}

const directory = await mkdtemp(join(tmpdir(), "thumbrella-upload-cli-"));
try {
  const file = join(directory, "media.png");
  await writeFile(file, new Uint8Array([1, 2, 3]));
  const unused = await run(false, file);
  assert.equal(unused.code, 1);
  assert.match(unused.stdout, /http:\/\/127\.0\.0\.1\/upload\/test\/media\.png/);
  assert.match(unused.stderr, /no data was sent/);
  const used = await run(true, file);
  assert.equal(used.code, 0);
  assert.equal(used.stderr, "");
  console.log("upload CLI exit status tests passed");
} finally {
  await rm(directory, { recursive: true, force: true });
}
