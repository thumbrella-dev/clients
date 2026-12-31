import type { UploadData, UploadInput, UploadOptions, UploadReader, UploadSource as UploadSourceType } from "./types.js";
import { UploadSource } from "./types.js";

const READY_TIMEOUT = 5_000;
const FRAME_SIZE = 16 * 1024;
const MAX_RANGE = 64 * 1024;

interface Reader {
  size: number;
  filename?: string;
  mime?: string;
  modified?: string | number | Date;
  read(offset: number, length: number): Promise<Uint8Array>;
  close(): Promise<void>;
}

interface NodeFile {
  stat(): Promise<{ size: number; mtimeMs: number }>;
  read(buffer: Uint8Array, offset: number, length: number, position: number): Promise<{ bytesRead: number }>;
  close(): Promise<void>;
}

interface NodeFs {
  open(path: string, flags: string): Promise<NodeFile>;
}

/** A live upload capability. The URL is usable only while the session remains open. */
export class UploadSession {
  private readyUrl: string;
  private readyTtl: number;
  readonly closed: Promise<void>;
  private socket: WebSocket;
  private reader: Reader;
  private failure: Error | undefined;
  private disposed = false;
  private active = false;
  private sent = 0;
  private cleanup: Promise<void> | undefined;
  private resolveClosed!: () => void;
  private rejectClosed!: (error: Error) => void;

  private constructor(socket: WebSocket, reader: Reader, url: string, ttl: number) {
    this.socket = socket;
    this.reader = reader;
    this.readyUrl = url;
    this.readyTtl = ttl;
    this.closed = new Promise<void>((resolve, reject) => {
      this.resolveClosed = resolve;
      this.rejectClosed = reject;
    });
    void this.closed.catch(() => {});
  }

  get url(): string { return this.readyUrl; }
  get ttl(): number { return this.readyTtl; }
  /** Number of media bytes successfully sent over the WebSocket. */
  get bytesSent(): number { return this.sent; }
  /** Failure encountered while serving a range, if any. */
  get error(): Error | undefined { return this.failure; }

  /** Stop serving data and close the socket and any SDK-opened file. */
  close(): void {
    if (this.disposed) return;
    this.disposed = true;
    if (this.socket.readyState === 0 || this.socket.readyState === 1) {
      try { this.socket.close(); } catch { /* the transport is already closing */ }
    }
    void this.closeReader().then(() => {
      if (this.failure) this.rejectClosed(this.failure);
      else this.resolveClosed();
    }, () => this.resolveClosed());
  }

  private closeReader(): Promise<void> {
    return this.cleanup ??= this.reader.close();
  }

  static async open(baseUrl: string, headers: Record<string, string>, input: UploadInput, options: UploadOptions = {}): Promise<UploadSession> {
    const source = asUploadSource(input, options);
    const reader = await prepareReader(source);
    let socket: WebSocket;
    try {
      socket = await createSocket(baseUrl, headers);
    } catch (error) {
      await reader.close();
      throw error;
    }
    const session = new UploadSession(socket, reader, "", 0);
    try {
      const ready = await session.ready(source);
      session.readyUrl = ready.url;
      session.readyTtl = ready.ttl;
      return session;
    } catch (error) {
      session.close();
      throw error;
    }
  }

  private ready(source: UploadSourceType): Promise<{ url: string; ttl: number }> {
    return new Promise((resolve, reject) => {
      let ready = false;
      let started = false;
      const timer = setTimeout(() => {
        const error = new Error("upload WebSocket did not become ready");
        this.failure = error;
        reject(error);
        this.close();
        this.rejectClosed(error);
      }, READY_TIMEOUT);
      const start = () => {
        if (started) return;
        started = true;
        try {
          const metadata = startMetadata(source, this.reader);
          this.socket.send(JSON.stringify({ type: "start", ...metadata }));
        } catch (error) {
          const failure = error instanceof Error ? error : new Error(String(error));
          this.failure = failure;
          clearTimeout(timer);
          reject(failure);
          this.close();
          this.rejectClosed(failure);
        }
      };
      this.socket.addEventListener("open", start);
      this.socket.addEventListener("message", (event) => {
        void this.message(event.data, (value) => {
          if (ready) return;
          ready = true;
          clearTimeout(timer);
          resolve(value);
        }, (error) => {
          if (!ready) {
            clearTimeout(timer);
            reject(error);
          }
        });
      });
      this.socket.addEventListener("error", () => {
        const error = new Error("upload WebSocket connection failed");
        this.failure ??= error;
        if (!ready) {
          clearTimeout(timer);
          reject(error);
        }
        this.close();
        this.rejectClosed(error);
      });
      this.socket.addEventListener("close", (event) => {
        clearTimeout(timer);
        void this.closeReader().catch(() => {});
        if (!ready) {
          const error = new Error("upload WebSocket closed before ready");
          this.failure ??= error;
          reject(error);
        }
        if (this.failure) {
          this.rejectClosed(this.failure);
        } else if (this.disposed || event.code === 1000 || event.code === 1001 || event.code === 1005) {
          this.resolveClosed();
        } else {
          const error = this.failure ?? new Error(`upload WebSocket closed (${event.code})`);
          this.failure = error;
          this.rejectClosed(error);
        }
      });
      if (this.socket.readyState === 1) start();
    });
  }

  private async message(
    data: unknown,
    ready: (value: { url: string; ttl: number }) => void,
    reject: (error: Error) => void,
  ): Promise<void> {
    if (typeof data !== "string") return;
    let message: Record<string, unknown>;
    try {
      const parsed: unknown = JSON.parse(data);
      if (!parsed || typeof parsed !== "object") return;
      message = parsed as Record<string, unknown>;
    } catch {
      return;
    }
    if (message.type === "ready") {
      if (typeof message.url !== "string" || !/^https?:\/\//.test(message.url)) {
        const error = new Error("upload server returned an invalid URL");
        this.failure = error;
        reject(error);
        this.close();
        return;
      }
      if (typeof message.ttl !== "number" || !Number.isSafeInteger(message.ttl) || message.ttl < 0) {
        const error = new Error("upload server returned an invalid ttl");
        this.failure = error;
        reject(error);
        this.close();
        return;
      }
      const ttl = message.ttl;
      ready({ url: message.url, ttl });
      return;
    }
    if (message.type === "error") {
      const error = new Error(typeof message.message === "string" ? message.message : "upload server error");
      this.failure = error;
      reject(error);
      this.close();
      this.rejectClosed(error);
      return;
    }
    if (message.type !== "range" || this.disposed) return;
    if (this.active) {
      this.rangeFailure(undefined, "server requested overlapping upload ranges");
      return;
    }
    const id = message.id;
    const offset = message.offset;
    const length = message.length;
    if (typeof id !== "number" || !Number.isSafeInteger(id) || typeof offset !== "number"
      || !Number.isSafeInteger(offset) || offset < 0 || typeof length !== "number"
      || !Number.isSafeInteger(length) || length <= 0 || length > MAX_RANGE
      || offset + length > this.reader.size) {
      this.rangeFailure(typeof id === "number" ? id : undefined, "invalid upload range");
      return;
    }
    this.active = true;
    try {
      let position = offset;
      const end = offset + length;
      while (position < end && !this.disposed) {
        const want = Math.min(FRAME_SIZE, end - position);
        const bytes = await this.reader.read(position, want);
        if (bytes.length === 0 || bytes.length > want) throw new Error("upload reader returned an invalid length");
        const buffer = bytes.buffer.slice(bytes.byteOffset, bytes.byteOffset + bytes.byteLength);
        if (buffer instanceof ArrayBuffer) this.socket.send(buffer);
        else this.socket.send(new Uint8Array(buffer).slice().buffer);
        this.sent += bytes.length;
        position += bytes.length;
      }
    } catch (error) {
      this.rangeFailure(id, error instanceof Error ? error.message : String(error));
    } finally {
      this.active = false;
    }
  }

  private rangeFailure(id: number | undefined, message: string): void {
    this.failure = new Error(message);
    if (this.socket.readyState === 1) {
      this.socket.send(JSON.stringify({ type: "error", ...(id === undefined ? {} : { id }), message }));
    }
    this.close();
    this.rejectClosed(this.failure);
  }
}

export function asUploadSource(input: UploadInput, options: UploadOptions = {}): UploadSource {
  if (input instanceof UploadSource) {
    return Object.keys(options).length ? new UploadSource(input.source, { ...input.options, ...options }) : input;
  }
  if (typeof input === "string" || isBlob(input) || isReader(input)) {
    return new UploadSource(input, options);
  }
  const { source, ...metadata } = input;
  return new UploadSource(source, { ...metadata, ...options });
}

function isBlob(value: unknown): value is Blob {
  if (typeof Blob !== "undefined" && value instanceof Blob) return true;
  return Object.prototype.toString.call(value) === "[object Blob]" || Object.prototype.toString.call(value) === "[object File]";
}

function isReader(value: unknown): value is UploadReader {
  return typeof value === "object" && value !== null && "read" in value && typeof value.read === "function"
    && "size" in value && typeof value.size === "number";
}

function node(): boolean {
  return typeof process !== "undefined" && !!process.versions?.node;
}

async function prepareReader(source: UploadSource): Promise<Reader> {
  const data = source.source;
  if (typeof data === "string") {
    if (!node()) throw new Error("file paths require Node; use a File, Blob, or UploadReader in browsers");
    if (data.includes("://")) throw new Error("upload paths must be local files, not URLs");
    const fsName = "node:fs/promises";
    const pathName = "node:path";
    const fs: NodeFs = await import(fsName);
    const path: { basename(path: string): string } = await import(pathName);
    const file = await fs.open(data, "r");
    try {
      const stat = await file.stat();
      validateSize(source.options.size, stat.size);
      return {
        size: stat.size,
        filename: path.basename(data),
        modified: stat.mtimeMs >= 0 ? Math.trunc(stat.mtimeMs) : undefined,
        async read(offset, length) {
          const data = new Uint8Array(length);
          const { bytesRead } = await file.read(data, 0, length, offset);
          return data.subarray(0, bytesRead);
        },
        close: () => file.close(),
      };
    } catch (error) {
      await file.close();
      throw error;
    }
  }
  if (isBlob(data)) {
    validateSize(source.options.size, data.size);
    const named = data as Blob & { name?: string; lastModified?: number };
    return {
      size: data.size,
      filename: named.name,
      mime: data.type || undefined,
      modified: named.lastModified,
      async read(offset, length) { return new Uint8Array(await data.slice(offset, offset + length).arrayBuffer()); },
      close: async () => {},
    };
  }
  if (isReader(data)) {
    validateSize(source.options.size, data.size);
    validateSize(data.size, data.size);
    return {
      size: data.size,
      filename: data.filename,
      mime: data.mime,
      modified: data.modified,
      async read(offset, length) {
        const value = await data.read(offset, length);
        return value instanceof Uint8Array ? value : new Uint8Array(value);
      },
      close: async () => {},
    };
  }
  throw new Error("upload requires a file path, Blob, or seekable UploadReader");
}

function validateSize(provided: number | undefined, actual: number): void {
  if (!Number.isSafeInteger(actual) || actual < 0) throw new Error("upload size must be a non-negative safe integer");
  if (provided !== undefined && (!Number.isSafeInteger(provided) || provided < 0 || provided !== actual)) {
    throw new Error("upload size does not match the source");
  }
}

function startMetadata(source: UploadSource, reader: Reader): Record<string, unknown> {
  const options = source.options;
  const last = options.modified ?? reader.modified;
  let modified: string | number | undefined;
  if (last instanceof Date) modified = last.getTime();
  else if (typeof last === "string" || typeof last === "number") modified = last;
  if (typeof modified === "number") {
    if (!Number.isFinite(modified) || modified < 0) throw new Error("upload modified value is invalid");
    modified = Math.trunc(modified);
  }
  return {
    size: reader.size,
    ...(options.filename ?? reader.filename ? { filename: options.filename ?? reader.filename } : {}),
    ...(options.extension ? { extension: options.extension } : {}),
    ...(options.mime ?? reader.mime ? { mime: options.mime ?? reader.mime } : {}),
    ...(options.etag ? { etag: options.etag } : {}),
    ...(modified !== undefined ? { modified } : {}),
  };
}

async function createSocket(baseUrl: string, headers: Record<string, string>): Promise<WebSocket> {
  const url = new URL(`${baseUrl}/upload`);
  if (url.protocol === "http:") url.protocol = "ws:";
  else if (url.protocol === "https:") url.protocol = "wss:";
  else throw new Error("upload requires an HTTP(S) server URL");
  let constructor: typeof WebSocket;
  if (typeof WebSocket !== "undefined") {
    constructor = WebSocket;
  } else if (node()) {
    const name = "ws";
    const module: { default?: typeof WebSocket } = await import(name);
    constructor = module.default ?? module as unknown as typeof WebSocket;
  } else {
    throw new Error("WebSocket is not available in this runtime");
  }
  const handshake = Object.entries(headers).find(([key]) => key.toLowerCase() === "x-tbr-handshake")?.[1];
  const authorization = Object.entries(headers).find(([key]) => key.toLowerCase() === "authorization")?.[1];
  const protocols: string[] = [];
  if (handshake !== undefined) protocols.push(`thumbrella.handshake.${encodeHandshake(handshake)}`);
  if (authorization !== undefined) {
    const token = authorization.replace(/^Bearer\s+/i, "").trim();
    if (token) protocols.push(`thumbrella.authorization.${encodeHandshake(token)}`);
  }
  if (protocols.length) return new constructor(url.href, protocols);
  return new constructor(url.href);
}

function encodeHandshake(value: string): string {
  const bytes = new TextEncoder().encode(value);
  let binary = "";
  for (const byte of bytes) binary += String.fromCharCode(byte);
  return btoa(binary).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
}
