/**
 * Open a local upload and print its capability URL. Keep running until the
 * server closes it or the process is interrupted. Exit nonzero if no data
 * was sent.
 *
 *   npx tsx scripts/upload.ts [--connect URL] <filename>
 */

import { Client } from "../src/index.js";
import type { UploadOptions } from "../src/index.js";

const usage = "usage: npx tsx scripts/upload.ts [--connect URL] [--mime MIME] [--etag ETAG] [--modified DATE] [--extension EXT] <filename>";

async function main(): Promise<void> {
  let connect: string | undefined;
  let filename: string | undefined;
  const options: UploadOptions = {};
  const args = process.argv.slice(2);
  for (let i = 0; i < args.length; i++) {
    const arg = args[i];
    if (arg === "--help" || arg === "-h") {
      console.log(usage);
      return;
    }
    if (arg === "--connect" || arg === "--mime" || arg === "--etag" || arg === "--modified" || arg === "--extension") {
      const value = args[++i];
      if (!value) throw new Error(`${arg} requires a value`);
      if (arg === "--connect") connect = value;
      if (arg === "--mime") options.mime = value;
      if (arg === "--etag") options.etag = value;
      if (arg === "--modified") options.modified = value;
      if (arg === "--extension") options.extension = value;
    } else if (arg.startsWith("-") && arg !== "-") {
      throw new Error(`unknown option: ${arg}`);
    } else if (filename) {
      throw new Error("only one filename is supported");
    } else {
      filename = arg;
    }
  }
  if (!filename) throw new Error(usage);
  const session = await new Client(connect).upload(filename, options);
  console.log(session.url);
  process.once("SIGINT", () => session.close());
  process.once("SIGTERM", () => session.close());
  await session.closed;
  if (session.bytesSent === 0) throw new Error("no data was sent over the upload socket");
}

main().catch((error: unknown) => {
  console.error(error instanceof Error ? error.message : String(error));
  process.exitCode = 1;
});
