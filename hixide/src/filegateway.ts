/**
 * The filesystem the interactive file picker (C-x C-f) talks to. A port, so the
 * session stays pure and testable: the real implementation wraps Node's
 * `node:fs`, and a test injects a fake. Opening a file selects its language
 * from raw bytes, then yields an {@link EditableSource} plus the
 * language-decoded buffer.
 */

import {
  closeSync,
  constants as nodeFsConstants,
  type Dirent,
  fstatSync,
  openSync,
  readdirSync,
  readSync,
  statSync,
  writeSync,
} from "node:fs";
import { basename, dirname, join } from "node:path";
import process from "node:process";
import { type EditableSource, fileSource } from "./editsource.ts";
import {
  byteInputFor,
  createByteLanguageDetector,
  decodeLanguageInput,
  languageForFile,
} from "./languages/language.ts";
import { binaryPreviewExtent } from "./languages/binary/binary.ts";
import {
  concatBytes,
  makeTempFileSync,
  removePathSync,
} from "./util/process.ts";

export interface DirEntry {
  readonly name: string;
  readonly isDir: boolean;
}

export interface FileGateway {
  /** The working directory the picker opens at when there is no current file. */
  cwd(): string;

  /** A directory's entries, or null when it cannot be read. */
  list(absDir: string): DirEntry[] | null;

  /** Open a file: its source and decoded buffer, or null on failure. */
  open(absPath: string): { source: EditableSource; text: string } | null;

  /** Join a directory and a path segment, normalized. */
  join(dir: string, segment: string): string;

  /** The parent directory of a path. */
  parent(path: string): string;

  /** The final path segment (for display). */
  base(path: string): string;
}

export interface SyncSpoolHandle {
  writeSync(bytes: Uint8Array): number;
  readSync(target: Uint8Array, position: number): number | null;
  close(): void;
}

export interface FileGatewayIo {
  cwd(): string;
  makeTempFileSync(options: { prefix: string }): string;
  openSpoolSync(path: string): SyncSpoolHandle;
  removeSync(path: string): void;
}

const defaultFileGatewayIo: FileGatewayIo = {
  cwd: () => process.cwd(),
  makeTempFileSync: (options) => makeTempFileSync(options),
  openSpoolSync: (path) => {
    const fd = openSync(
      path,
      nodeFsConstants.O_RDWR | nodeFsConstants.O_TRUNC |
        nodeFsConstants.O_NOFOLLOW,
    );
    return {
      writeSync: (bytes) => writeSync(fd, bytes),
      readSync: (target, position) => {
        const n = readSync(fd, target, 0, target.length, position);
        return n === 0 ? null : n;
      },
      close: () => closeSync(fd),
    };
  },
  removeSync: (path) => removePathSync(path),
};

export function realFileGateway(
  io: FileGatewayIo = defaultFileGatewayIo,
): FileGateway {
  return {
    cwd: () => {
      try {
        return io.cwd();
      } catch {
        return ".";
      }
    },
    list: (absDir) => {
      try {
        return readdirSync(absDir, { withFileTypes: true }).map((e) => ({
          name: e.name,
          isDir: isDir(absDir, e),
        }));
      } catch {
        return null;
      }
    },
    open: (absPath) => {
      try {
        return openFileSync(absPath, io);
      } catch {
        return null;
      }
    },
    join: (dir, segment) => join(dir, segment),
    parent: (path) => dirname(path),
    base: (path) => basename(path),
  };
}

function openFileSync(
  path: string,
  io: FileGatewayIo,
): { source: EditableSource; text: string } {
  const file = openSync(
    path,
    nodeFsConstants.O_RDONLY | (nodeFsConstants.O_NONBLOCK ?? 0),
  );
  let spool: SyncSpool | undefined;
  const takeSpool = (): SyncSpool | undefined => {
    const taken = spool;
    spool = undefined;
    return taken;
  };
  try {
    const stat = fstatSync(file);
    if (!stat.isFile()) {
      throw new TypeError("hixide: the file picker only opens regular files.");
    }
    const filenameLanguage = languageForFile(path);
    const knownByteLanguage = byteInputFor(filenameLanguage) !== undefined
      ? filenameLanguage
      : undefined;
    const detector = knownByteLanguage === undefined
      ? createByteLanguageDetector()
      : undefined;
    const previewByteLimit = knownByteLanguage === undefined
      ? detector!.previewByteLimit
      : byteInputFor(knownByteLanguage)!.previewByteLimit;
    const prefix = new Uint8Array(previewByteLimit);
    const buffer = new Uint8Array(64 * 1024);
    const chunks: Uint8Array[] = [];
    let retainedBytes = 0;
    let prefixLength = 0;
    let totalBytes = 0;
    let remaining = stat.size > 0 ? stat.size : undefined;
    let selectedByteLanguage = knownByteLanguage;
    let reachedEof = false;

    const discardRetained = () => {
      chunks.length = 0;
      retainedBytes = 0;
      disposeSyncSpool(takeSpool(), io);
    };
    const ensureSpool = (): SyncSpoolHandle => {
      if (spool !== undefined) return spool.handle;
      const spoolPath = io.makeTempFileSync({ prefix: "hixide-input-" });
      let handle: SyncSpoolHandle;
      try {
        handle = io.openSpoolSync(spoolPath);
      } catch (error) {
        io.removeSync(spoolPath);
        throw error;
      }
      spool = { handle, path: spoolPath };
      for (const chunk of chunks) writeAllSync(handle, chunk);
      chunks.length = 0;
      retainedBytes = 0;
      return handle;
    };
    const retain = (bytes: Uint8Array) => {
      if (
        spool === undefined && retainedBytes + bytes.length <= previewByteLimit
      ) {
        chunks.push(bytes.slice());
        retainedBytes += bytes.length;
      } else {
        writeAllSync(ensureSpool(), bytes);
      }
    };

    while (remaining === undefined || remaining > 0) {
      const read = readSync(
        file,
        remaining === undefined
          ? buffer
          : buffer.subarray(0, Math.min(buffer.length, remaining)),
      );
      if (read === 0) {
        reachedEof = true;
        break;
      }
      if (remaining !== undefined) remaining -= read;
      const bytes = buffer.subarray(0, read);
      const prefixTake = Math.min(
        bytes.length,
        prefix.length - prefixLength,
      );
      if (prefixTake > 0) {
        prefix.set(bytes.subarray(0, prefixTake), prefixLength);
        prefixLength += prefixTake;
      }
      totalBytes += bytes.length;

      if (selectedByteLanguage === undefined) {
        selectedByteLanguage = detector!.write(bytes);
        if (selectedByteLanguage !== undefined) discardRetained();
      }
      if (selectedByteLanguage !== undefined) {
        const selectedInput = byteInputFor(selectedByteLanguage)!;
        if (prefixLength >= selectedInput.previewByteLimit) break;
      } else {
        retain(bytes);
      }
    }
    if (selectedByteLanguage === undefined) {
      selectedByteLanguage = detector!.finish();
      if (selectedByteLanguage !== undefined) discardRetained();
    }
    if (selectedByteLanguage !== undefined) {
      const selectedInput = byteInputFor(selectedByteLanguage)!;
      const shownLength = Math.min(
        prefixLength,
        selectedInput.previewByteLimit,
      );
      const current = fstatSync(file);
      const reportedBytes = current.size > 0 ? current.size : undefined;
      const extent = binaryPreviewExtent(
        shownLength,
        totalBytes,
        reachedEof,
        reportedBytes,
      );
      const decoded = selectedInput.decoder.decode(
        prefix.subarray(0, shownLength),
      );
      return {
        source: fileSource(path, selectedByteLanguage, {
          encode: decoded.encode,
          renderExtent: extent,
        }),
        text: decoded.text,
      };
    }

    let bytes: Uint8Array;
    if (spool !== undefined) {
      bytes = readAllSync(spool.handle, totalBytes);
    } else {
      bytes = concatBytes(chunks, totalBytes);
    }
    const decoded = decodeLanguageInput(path, bytes, {
      byteLanguageDetectionComplete: true,
    });
    return {
      source: fileSource(path, decoded.language, {
        encode: decoded.source.encode,
        renderExtent: { byteLength: bytes.length, complete: true },
      }),
      text: decoded.source.text,
    };
  } finally {
    try {
      closeSync(file);
    } finally {
      disposeSyncSpool(takeSpool(), io);
    }
  }
}

interface SyncSpool {
  readonly handle: SyncSpoolHandle;
  readonly path: string;
}

function readAllSync(
  handle: SyncSpoolHandle,
  totalBytes: number,
): Uint8Array {
  const bytes = new Uint8Array(totalBytes);
  let offset = 0;
  while (offset < bytes.length) {
    const read = handle.readSync(bytes.subarray(offset), offset);
    if (read === null || read === 0) {
      throw new Error(
        "hixide: temporary file ended before all input bytes were read.",
      );
    }
    offset += read;
  }
  return bytes;
}

function writeAllSync(handle: SyncSpoolHandle, bytes: Uint8Array): void {
  let offset = 0;
  while (offset < bytes.length) {
    const written = handle.writeSync(bytes.subarray(offset));
    if (written <= 0) {
      throw new Error("hixide: temporary file accepted no bytes.");
    }
    offset += written;
  }
}

function disposeSyncSpool(
  spool: SyncSpool | undefined,
  io: FileGatewayIo,
): void {
  if (spool === undefined) return;
  try {
    spool.handle.close();
  } finally {
    io.removeSync(spool.path);
  }
}

export const _internal = { defaultFileGatewayIo };

/** Resolve symlinks so a link to a directory is offered as one. */
function isDir(dir: string, e: Dirent): boolean {
  if (e.isDirectory()) return true;
  if (!e.isSymbolicLink()) return false;
  try {
    return statSync(join(dir, e.name)).isDirectory();
  } catch {
    return false;
  }
}
