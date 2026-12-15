/**
 * Reading the GitHub webhook relay, which writes each delivery of the
 * organization's webhook to every TCP connection open to it the moment GitHub
 * makes the delivery, and keeps nothing for a subscriber that is not
 * connected.
 *
 * Each delivery reaches a subscriber as a frame: the length of the HTTP
 * request GitHub made, as a 32-bit big-endian unsigned integer, and then that
 * request.
 */

import { Buffer } from "node:buffer";
import { createConnection } from "node:net";
import { Readable } from "node:stream";
import { describeFailure } from "./describe-failure.ts";

/** One delivery of the organization's webhook. */
export interface GitHubDelivery {
  /** The kind of activity, from the `X-GitHub-Event` header. */
  readonly event: string;

  /** The body GitHub signed, parsed. */
  readonly payload: unknown;

  /**
   * When GitHub made the delivery, in milliseconds since the epoch by
   * GitHub's clock, from the time-based UUID in its `X-GitHub-Delivery`
   * header, or `undefined` when that header holds no such UUID.
   */
  readonly made?: number;
}

/** A connection to the relay, as far as a subscriber uses one. */
export interface RelayConnection {
  readonly readable: ReadableStream<Uint8Array>;
  close(): void;
}

/** Opens a connection to the relay, giving up when `signal` aborts. */
export type RelayConnect = (signal?: AbortSignal) => Promise<RelayConnection>;

/** What a frame from the relay carried: a delivery, or why it carried none. */
export type RelayFrame =
  | { readonly delivery: GitHubDelivery; readonly unreadable?: undefined }
  | { readonly delivery?: undefined; readonly unreadable: string };

/**
 * The longest frame a reader accepts. The relay drops a subscriber once 32
 * MiB of deliveries are waiting for it, so no frame it sends is longer.
 */
export const MAX_FRAME_BYTES = 32 * 1024 * 1024;

const DECODER = new TextDecoder();

/**
 * Parse a strict `host:port` or `[ipv6]:port` endpoint without credentials,
 * paths, queries, fragments, or surrounding whitespace.
 */
export function parseHostPort(
  address: string,
): { readonly host: string; readonly port: number } {
  if (address !== address.trim() || /[\s/@?#]/.test(address)) {
    throw new Error(`"${address}" is not host:port`);
  }
  const colon = address.lastIndexOf(":");
  if (colon <= 0) {
    throw new Error(`"${address}" names no port`);
  }
  const rawHost = address.slice(0, colon);
  const rawPort = address.slice(colon + 1);
  if (!/^\d+$/.test(rawPort)) {
    throw new Error(`"${address}" is not host:port`);
  }
  const port = Number(rawPort);
  if (!Number.isInteger(port) || port <= 0 || port > 65535) {
    throw new Error(`"${address}" names no port`);
  }
  if (rawHost.startsWith("[") || rawHost.endsWith("]")) {
    if (!rawHost.startsWith("[") || !rawHost.endsWith("]")) {
      throw new Error(`"${address}" is not host:port`);
    }
    const inner = rawHost.slice(1, -1);
    if (inner === "" || inner.includes("[") || inner.includes("]")) {
      throw new Error(`"${address}" is not host:port`);
    }
    return { host: inner, port };
  }
  if (rawHost.includes(":")) {
    throw new Error(`"${address}" is not host:port`);
  }
  return { host: rawHost, port };
}

/**
 * Returns the `RelayConnect` for the relay at `address`, as `host:port`, with
 * TCP keepalive on each connection, or `undefined` for an empty address. An
 * address that names no host and port fails each connection.
 */
export function relayAddress(address: string): RelayConnect | undefined {
  if (address === "") return undefined;
  return async (signal) => {
    const { host, port } = parseHostPort(address);
    return await connectTcp(host, port, signal);
  };
}

function connectTcp(
  host: string,
  port: number,
  signal?: AbortSignal,
): Promise<RelayConnection> {
  return new Promise((resolve, reject) => {
    if (signal?.aborted) {
      reject(signal.reason);
      return;
    }
    const socket = createConnection({ host, port });
    const abort = () => {
      socket.destroy();
      reject(signal?.reason);
    };
    const onError = (error: Error) => {
      signal?.removeEventListener("abort", abort);
      reject(error);
    };
    signal?.addEventListener("abort", abort, { once: true });
    socket.once("error", onError);
    socket.once("connect", () => {
      signal?.removeEventListener("abort", abort);
      socket.off("error", onError);
      try {
        socket.setKeepAlive(true);
      } catch (error) {
        socket.destroy();
        reject(error);
        return;
      }
      resolve({
        readable: Readable.toWeb(socket),
        close: () => socket.destroy(),
      });
    });
  });
}

/**
 * Reads the next frame from `frames`, and returns what it carried, or
 * `undefined` when the stream ends before a whole frame has arrived. Throws
 * for a frame longer than `MAX_FRAME_BYTES`, which shows that the stream is
 * not the relay's.
 */
export async function readDelivery(
  frames: FrameReader,
): Promise<RelayFrame | undefined> {
  const prefix = await frames.read(4);
  if (prefix === undefined) return undefined;
  const length = new DataView(
    prefix.buffer,
    prefix.byteOffset,
    prefix.byteLength,
  ).getUint32(0);
  if (length > MAX_FRAME_BYTES) {
    throw new Error(
      `a frame of ${length} bytes is longer than the relay sends`,
    );
  }
  const request = await frames.read(length);
  return request === undefined ? undefined : parseDelivery(request);
}

/** Reads a byte stream in pieces of the lengths asked for. */
export class FrameReader {
  #reader: ReadableStreamDefaultReader<Uint8Array>;
  #chunks: Uint8Array[] = [];
  #held = 0;

  /** Constructs an instance which reads `readable`. */
  constructor(readable: ReadableStream<Uint8Array>) {
    this.#reader = readable.getReader();
  }

  /**
   * Reads the next `length` bytes, or returns `undefined` when the stream
   * ends first.
   */
  async read(length: number): Promise<Uint8Array | undefined> {
    while (this.#held < length) {
      const { done, value } = await this.#reader.read();
      if (done) return undefined;
      this.#chunks.push(value);
      this.#held += value.length;
    }
    this.#held -= length;
    const first = this.#chunks[0];
    if (first !== undefined && first.length >= length) {
      this.#take(first, length);
      return first.subarray(0, length);
    }
    const bytes = new Uint8Array(length);
    let filled = 0;
    let emptied = 0;
    for (const chunk of this.#chunks) {
      const taken = Math.min(chunk.length, length - filled);
      bytes.set(chunk.subarray(0, taken), filled);
      filled += taken;
      if (taken < chunk.length) {
        this.#chunks[emptied] = chunk.subarray(taken);
        break;
      }
      emptied++;
      if (filled === length) break;
    }
    this.#chunks.splice(0, emptied);
    return bytes;
  }

  /** Resolves with true when the stream ends with no unread bytes remaining. */
  async ended(): Promise<boolean> {
    while (this.#held === 0) {
      const { done, value } = await this.#reader.read();
      if (done) return true;
      this.#chunks.push(value);
      this.#held += value.length;
    }
    return false;
  }

  /** Ends the stream, so that a read under way returns `undefined`. */
  cancel(): void {
    this.#reader.cancel().catch(() => {});
  }

  /** Stops reading the stream. */
  release(): void {
    this.#reader.releaseLock();
  }

  /** Helper for `read()`, which drops `length` bytes from `chunk`, the first. */
  #take(chunk: Uint8Array, length: number): void {
    if (length === chunk.length) this.#chunks.shift();
    else this.#chunks[0] = chunk.subarray(length);
  }
}

function parseDelivery(request: Uint8Array): RelayFrame {
  const end = headEnd(request);
  if (end === -1) return { unreadable: "a request had no end to its head" };
  const headers = new Map<string, string>();
  const head = DECODER.decode(request.subarray(0, end));
  for (const line of head.split("\r\n").slice(1)) {
    const colon = line.indexOf(":");
    if (colon > 0) {
      headers.set(
        line.slice(0, colon).trim().toLowerCase(),
        line.slice(colon + 1).trim(),
      );
    }
  }
  const event = headers.get("x-github-event");
  if (event === undefined) return { unreadable: "a request named no event" };
  const body = DECODER.decode(request.subarray(end + 4));
  const made = madeAt(headers.get("x-github-delivery"));
  try {
    const form = headers.get("content-type")?.startsWith(
      "application/x-www-form-urlencoded",
    );
    const json = form ? new URLSearchParams(body).get("payload") : body;
    if (json === null) throw new Error("the form carries no payload");
    return { delivery: { event, payload: JSON.parse(json), made } };
  } catch (error) {
    return {
      unreadable: `a ${event} delivery could not be read: ${
        describeFailure(error)
      }`,
    };
  }
}

function madeAt(id: string | undefined): number | undefined {
  const parts = id?.match(
    /^([0-9a-f]{8})-([0-9a-f]{4})-1([0-9a-f]{3})-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/i,
  );
  if (!parts) return undefined;
  const ticks = BigInt(`0x${parts[3]}${parts[2]}${parts[1]}`);
  const GREGORIAN_TO_UNIX_MS = 12_219_292_800_000;
  return Number(ticks / 10_000n) - GREGORIAN_TO_UNIX_MS;
}

function headEnd(request: Uint8Array): number {
  return Buffer.from(request.buffer, request.byteOffset, request.byteLength)
    .indexOf("\r\n\r\n");
}
