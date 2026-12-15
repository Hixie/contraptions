import { constants as fsConstants } from "node:fs";
import { open as openFile } from "node:fs/promises";
import process from "node:process";
import { isatty } from "node:tty";
import type { Language, RenderInputExtent } from "./languages/language.ts";
import {
  byteInputFor,
  createByteLanguageDetector,
  languageForFile,
} from "./languages/language.ts";
import { binaryPreviewExtent } from "./languages/binary/binary.ts";
import { concatBytes, makeTempFile, removePath } from "./util/process.ts";

const MAX_RETAINED_INPUT_BYTES = 256 * 1024;

export interface BufferedViewInput {
  readonly kind: "bytes";
  readonly bytes: Uint8Array;

  /** A raw-byte language established before the retained preview was decoded. */
  readonly language?: Language;

  /** The streamed detector consumed all bytes without selecting a byte
   * language. Later decoding can proceed directly as text. */
  readonly byteLanguageDetectionComplete?: boolean;

  readonly extent: RenderInputExtent;
}

export interface RenderedStreamInput {
  readonly kind: "rendered-stream";
  readonly language: Language;
  readonly chunks: AsyncIterable<Uint8Array>;
  readonly lineCount: number | undefined;
  readonly dispose: () => void | Promise<void>;
}

export type LoadedViewInput = BufferedViewInput | RenderedStreamInput;

/** Load source bytes while bounding binary previews and streaming full dumps. */
export async function loadViewInput(
  path: string | undefined,
  fileName: string | undefined,
  explicitLanguage: Language | undefined,
  interactive: boolean,
  streamRendered = true,
  io: LoadInputIo = defaultLoadInputIo,
): Promise<LoadedViewInput> {
  const filenameLanguage = explicitLanguage ?? languageForFile(fileName);
  const knownByteLanguage = byteInputFor(filenameLanguage) !== undefined
    ? filenameLanguage
    : undefined;
  const source = path === undefined
    ? openStdinChunkSource()
    : await openFileChunkSource(path, io);

  if (
    knownByteLanguage !== undefined &&
    !interactive && streamRendered
  ) {
    return directRenderedStream(source, knownByteLanguage);
  }
  return await loadViewInputFromSource(
    source,
    {
      knownByteLanguage,
      detectByteLanguage: explicitLanguage === undefined,
      interactive,
      streamRendered,
    },
    io,
  );
}

interface ChunkSourceBase {
  readonly chunks: AsyncIterable<Uint8Array>;
  readonly dispose: () => void | Promise<void>;
}

interface RegularFileChunkSource extends ChunkSourceBase {
  readonly kind: "regular-file";
  readonly snapshotBytes: number | undefined;
  readonly byteCount: () => number | undefined | Promise<number | undefined>;
}

interface StreamChunkSource extends ChunkSourceBase {
  readonly kind: "stream";
}

type ChunkSource = RegularFileChunkSource | StreamChunkSource;

function directRenderedStream(
  source: ChunkSource,
  language: Language,
): RenderedStreamInput {
  const input = byteInputFor(language)!;
  const byteLength = source.kind === "regular-file"
    ? source.snapshotBytes
    : undefined;
  return {
    kind: "rendered-stream",
    language,
    chunks: source.chunks,
    lineCount: byteLength === undefined
      ? undefined
      : input.renderedByteLineCount(byteLength),
    dispose: source.dispose,
  };
}

export interface OpenFile {
  read(buffer: Uint8Array): Promise<number | null>;
  write(data: Uint8Array): Promise<number>;
  rewind(): Promise<void> | void;
  stat(): Promise<{ isFile: boolean; size: number }>;
  close(): Promise<void> | void;
}

export interface LoadInputIo {
  openRead(path: string): Promise<OpenFile>;
  openSpool(path: string): Promise<OpenFile>;
  makeTempFile(options: { prefix: string }): Promise<string>;
  remove(path: string): Promise<void>;
}

const defaultLoadInputIo: LoadInputIo = {
  openRead: (path) => openNodeFile(path, "r"),
  openSpool: (path) =>
    openNodeFile(
      path,
      fsConstants.O_RDWR | fsConstants.O_TRUNC | fsConstants.O_NOFOLLOW,
    ),
  makeTempFile: (options) => makeTempFile(options),
  remove: (path) => removePath(path),
};

async function openNodeFile(
  path: string,
  flags: string | number,
): Promise<OpenFile> {
  const handle = await openFile(path, flags);
  let readPosition: number | null = null;
  let closed = false;
  return {
    async read(buffer) {
      const { bytesRead } = await handle.read(
        buffer,
        0,
        buffer.length,
        readPosition,
      );
      if (bytesRead === 0) return null;
      if (readPosition !== null) readPosition += bytesRead;
      return bytesRead;
    },
    async write(data) {
      const { bytesWritten } = await handle.write(data, 0, data.length, null);
      return bytesWritten;
    },
    rewind() {
      readPosition = 0;
    },
    async stat() {
      const st = await handle.stat();
      return { isFile: st.isFile(), size: st.size };
    },
    async close() {
      if (closed) return;
      closed = true;
      await handle.close();
    },
  };
}

async function openFileChunkSource(
  path: string,
  io: LoadInputIo,
): Promise<ChunkSource> {
  const file = await io.openRead(path);
  try {
    const stat = await file.stat();
    const snapshotBytes = stat.isFile && stat.size > 0 ? stat.size : undefined;
    return fileChunkSource(file, snapshotBytes, stat.isFile);
  } catch (error) {
    await file.close();
    throw error;
  }
}

function fileChunkSource(
  file: OpenFile,
  snapshotBytes: number | undefined,
  regularFile: boolean,
): ChunkSource {
  let disposed = false;
  const dispose = async (): Promise<void> => {
    if (disposed) return;
    disposed = true;
    await file.close();
  };
  const chunks = (async function* () {
    try {
      yield* readOpenFileChunks(file, snapshotBytes);
    } finally {
      await dispose();
    }
  })();
  if (!regularFile) return { kind: "stream", chunks, dispose };
  return {
    kind: "regular-file",
    chunks,
    dispose,
    snapshotBytes,
    async byteCount(): Promise<number | undefined> {
      const stat = await file.stat();
      return stat.isFile && stat.size > 0 ? stat.size : undefined;
    },
  };
}

function openStdinChunkSource(): StreamChunkSource {
  if (isatty(0)) {
    return {
      kind: "stream",
      chunks: (async function* () {})(),
      dispose: () => {},
    };
  }
  const stdin = process.stdin;
  if (stdin.readableEnded || stdin.destroyed) {
    return {
      kind: "stream",
      chunks: (async function* () {})(),
      dispose: () => {},
    };
  }
  const queue: Uint8Array[] = [];
  let detached = false;
  let failure: unknown;
  let wake: (() => void) | undefined;
  const notify = () => {
    const resolve = wake;
    wake = undefined;
    resolve?.();
  };
  const onData = (chunk: Uint8Array) => {
    if (chunk.length > 0) queue.push(chunk);
    stdin.pause();
    notify();
  };
  const detach = () => {
    if (detached) return;
    detached = true;
    stdin.off("data", onData);
    stdin.off("end", detach);
    stdin.off("error", onError);
    stdin.pause();
    if ("unref" in stdin && typeof stdin.unref === "function") {
      stdin.unref();
    }
    notify();
  };
  const onError = (error: unknown) => {
    failure = error;
    detach();
  };
  stdin.on("data", onData);
  stdin.on("end", detach);
  stdin.on("error", onError);
  stdin.pause();
  const chunks = (async function* () {
    try {
      for (;;) {
        while (queue.length === 0 && !detached) {
          if (stdin.readableEnded || stdin.destroyed) {
            detach();
            break;
          }
          const nextEvent = new Promise<void>((resolve) => wake = resolve);
          stdin.resume();
          await nextEvent;
        }
        if (failure !== undefined) throw failure;
        const next = queue.shift();
        if (next === undefined) return;
        yield next;
      }
    } finally {
      detach();
    }
  })();
  return { kind: "stream", chunks, dispose: detach };
}

interface Spool {
  readonly file: OpenFile;
  readonly path: string;
}

interface LoadViewInputFromSourceOptions {
  readonly knownByteLanguage: Language | undefined;
  readonly detectByteLanguage: boolean;
  readonly interactive: boolean;
  readonly streamRendered: boolean;
}

async function loadViewInputFromSource(
  source: ChunkSource,
  options: LoadViewInputFromSourceOptions,
  io: LoadInputIo = defaultLoadInputIo,
): Promise<LoadedViewInput> {
  const {
    knownByteLanguage,
    detectByteLanguage,
    interactive,
    streamRendered,
  } = options;
  const snapshotBytes = source.kind === "regular-file"
    ? source.snapshotBytes
    : undefined;
  const iterator = source.chunks[Symbol.asyncIterator]();
  const detector = detectByteLanguage && knownByteLanguage === undefined
    ? createByteLanguageDetector()
    : undefined;
  const previewByteLimit = knownByteLanguage === undefined
    ? detector?.previewByteLimit ?? 0
    : byteInputFor(knownByteLanguage)!.previewByteLimit;
  const prefix = interactive && previewByteLimit > 0
    ? new Uint8Array(previewByteLimit)
    : undefined;
  const chunks: Uint8Array[] = [];
  let retainedBytes = 0;
  let prefixLength = 0;
  let totalBytes = 0;
  let selectedByteLanguage = knownByteLanguage;
  let spool: Spool | undefined;
  let sourceTransferred = false;

  const takeSpool = (): Spool | undefined => {
    const taken = spool;
    spool = undefined;
    return taken;
  };
  const discardRetainedInput = async () => {
    chunks.length = 0;
    retainedBytes = 0;
    await disposeSpool(takeSpool(), io);
  };
  const ensureSpool = async (): Promise<OpenFile> => {
    if (spool !== undefined) return spool.file;
    const path = await io.makeTempFile({ prefix: "hixide-input-" });
    let file: OpenFile;
    try {
      file = await io.openSpool(path);
    } catch (error) {
      await io.remove(path);
      throw error;
    }
    spool = { file, path };
    for (const chunk of chunks) await writeAll(file, chunk);
    chunks.length = 0;
    retainedBytes = 0;
    return file;
  };
  const retain = async (value: Uint8Array) => {
    if (
      spool === undefined &&
      retainedBytes + value.length <=
        Math.max(previewByteLimit, MAX_RETAINED_INPUT_BYTES)
    ) {
      chunks.push(value.slice());
      retainedBytes += value.length;
    } else {
      await writeAll(await ensureSpool(), value);
    }
  };
  const streamRetained = async (
    continuation: boolean,
    language: Language,
  ): Promise<RenderedStreamInput> => {
    const initialSpool = takeSpool();
    try {
      if (initialSpool !== undefined) {
        await initialSpool.file.rewind();
      }
      const initialChunks = chunks.splice(0);
      retainedBytes = 0;
      sourceTransferred = continuation;
      return renderedStreamFromRetained(
        initialChunks,
        initialSpool,
        continuation ? { iterator, source } : undefined,
        language,
        snapshotBytes,
        io,
      );
    } catch (error) {
      sourceTransferred = false;
      await disposeSpool(initialSpool, io);
      throw error;
    }
  };

  try {
    for (;;) {
      const { value, done } = await iterator.next();
      if (done) break;
      if (value === undefined || value.length === 0) continue;

      if (prefix !== undefined) {
        const prefixTake = Math.min(
          value.length,
          prefix.length - prefixLength,
        );
        if (prefixTake > 0) {
          prefix.set(value.subarray(0, prefixTake), prefixLength);
          prefixLength += prefixTake;
        }
      }
      totalBytes += value.length;

      if (selectedByteLanguage === undefined) {
        selectedByteLanguage = detector?.write(value);
      }
      if (selectedByteLanguage !== undefined && interactive) {
        const selectedInput = byteInputFor(selectedByteLanguage)!;
        if (chunks.length > 0 || spool !== undefined) {
          await discardRetainedInput();
        }
        if (source.kind === "stream") {
          return bufferedByteInput(
            prefix!.subarray(
              0,
              Math.min(prefixLength, selectedInput.previewByteLimit),
            ),
            selectedByteLanguage,
            prefixLength,
            false,
          );
        }
        if (prefixLength >= selectedInput.previewByteLimit) {
          const currentBytes = await source.byteCount();
          const extent = binaryPreviewExtent(
            prefixLength,
            totalBytes,
            false,
            currentBytes,
          );
          return bufferedByteInput(
            prefix!.subarray(0, selectedInput.previewByteLimit),
            selectedByteLanguage,
            extent.byteLength,
            extent.complete,
          );
        }
        continue;
      }
      await retain(value);
      if (
        streamRendered && selectedByteLanguage !== undefined
      ) {
        return await streamRetained(true, selectedByteLanguage);
      }
    }

    if (selectedByteLanguage === undefined) {
      selectedByteLanguage = detector?.finish();
      if (selectedByteLanguage !== undefined && interactive) {
        await discardRetainedInput();
      }
    }
    if (selectedByteLanguage !== undefined) {
      if (interactive) {
        const selectedInput = byteInputFor(selectedByteLanguage)!;
        return bufferedByteInput(
          prefix!.subarray(
            0,
            Math.min(prefixLength, selectedInput.previewByteLimit),
          ),
          selectedByteLanguage,
          totalBytes,
          true,
        );
      }
      if (streamRendered) {
        return await streamRetained(false, selectedByteLanguage);
      }
    }

    let bytes: Uint8Array;
    if (spool !== undefined) {
      await spool.file.rewind();
      bytes = await readAllFromOpenFile(spool.file, totalBytes);
    } else {
      bytes = concatBytes(chunks, totalBytes);
    }
    return {
      kind: "bytes",
      bytes,
      ...(selectedByteLanguage ? { language: selectedByteLanguage } : {}),
      ...(detector !== undefined && selectedByteLanguage === undefined
        ? { byteLanguageDetectionComplete: true }
        : {}),
      extent: { byteLength: bytes.length, complete: true },
    };
  } finally {
    try {
      if (!sourceTransferred) await stopChunkSource(iterator, source);
    } finally {
      await disposeSpool(takeSpool(), io);
    }
  }
}

function bufferedByteInput(
  bytes: Uint8Array,
  language: Language,
  byteLength: number,
  complete: boolean,
): BufferedViewInput {
  return {
    kind: "bytes",
    bytes,
    language,
    extent: { byteLength, complete },
  };
}

async function stopChunkSource(
  iterator: AsyncIterator<Uint8Array>,
  source: ChunkSource,
): Promise<void> {
  const disposal = source.dispose();
  try {
    await iterator.return?.();
  } finally {
    await disposal;
  }
}

function renderedStreamFromRetained(
  initialChunks: Uint8Array[],
  initialSpool: Spool | undefined,
  continuation:
    | {
      readonly iterator: AsyncIterator<Uint8Array>;
      readonly source: ChunkSource;
    }
    | undefined,
  language: Language,
  byteLength: number | undefined,
  io: LoadInputIo,
): RenderedStreamInput {
  const input = byteInputFor(language)!;
  let spool = initialSpool;
  let disposed = false;
  const disposeInitial = async () => {
    const taken = spool;
    spool = undefined;
    await disposeSpool(taken, io);
  };
  const dispose = async () => {
    if (disposed) return;
    disposed = true;
    try {
      if (continuation !== undefined) {
        await stopChunkSource(continuation.iterator, continuation.source);
      }
    } finally {
      await disposeInitial();
    }
  };
  const chunks = (async function* () {
    try {
      if (spool !== undefined) {
        yield* readOpenFileChunks(spool.file);
      } else {
        for (const chunk of initialChunks) yield chunk;
      }
      initialChunks.length = 0;
      await disposeInitial();
      if (continuation !== undefined) {
        for (;;) {
          const { value, done } = await continuation.iterator.next();
          if (done) break;
          if (value !== undefined && value.length > 0) yield value;
        }
      }
    } finally {
      await dispose();
    }
  })();
  return {
    kind: "rendered-stream",
    language,
    chunks,
    lineCount: byteLength === undefined
      ? undefined
      : input.renderedByteLineCount(byteLength),
    dispose,
  };
}

async function disposeSpool(
  spool: Spool | undefined,
  io: LoadInputIo,
): Promise<void> {
  if (spool === undefined) return;
  try {
    await spool.file.close();
  } finally {
    await io.remove(spool.path);
  }
}

async function readAllFromOpenFile(
  file: OpenFile,
  totalBytes: number,
): Promise<Uint8Array> {
  const bytes = new Uint8Array(totalBytes);
  let offset = 0;
  while (offset < bytes.length) {
    const read = await file.read(bytes.subarray(offset));
    if (read === null || read === 0) {
      throw new Error(
        "hixide: temporary file ended before all input bytes were read.",
      );
    }
    offset += read;
  }
  return bytes;
}

interface AsyncWriter {
  write(data: Uint8Array): Promise<number>;
}

async function writeAll(writer: AsyncWriter, data: Uint8Array): Promise<void> {
  let offset = 0;
  while (offset < data.length) {
    const written = await writer.write(data.subarray(offset));
    if (written <= 0) {
      throw new Error("hixide: temporary file accepted no bytes.");
    }
    offset += written;
  }
}

async function* readOpenFileChunks(
  source: OpenFile,
  maxBytes?: number,
): AsyncGenerator<Uint8Array> {
  const buffer = new Uint8Array(64 * 1024);
  let remaining = maxBytes;
  while (remaining === undefined || remaining > 0) {
    const target = remaining === undefined
      ? buffer
      : buffer.subarray(0, Math.min(buffer.length, remaining));
    const read = await source.read(target);
    if (read === null || read === 0) return;
    if (remaining !== undefined) remaining -= read;
    yield buffer.subarray(0, read);
  }
}

export const _internal = {
  defaultLoadInputIo,
  loadViewInputFromSource,
};
