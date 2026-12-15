/**
 * Operating-system process, environment, and temporary-file helpers built on
 * Node's standard library.
 */

import { spawn, spawnSync } from "node:child_process";
import {
  accessSync,
  closeSync,
  constants as fsConstants,
  lstatSync,
  mkdtempSync,
  openSync,
  rmdirSync,
  rmSync,
  statSync,
  unlinkSync,
} from "node:fs";
import {
  lstat,
  open as openAsync,
  rm,
  rmdir,
  unlink,
} from "node:fs/promises";
import { tmpdir } from "node:os";
import { delimiter, join } from "node:path";
import process from "node:process";

export interface CommandResult {
  readonly success: boolean;
  readonly code: number;
  readonly stdout: Uint8Array<ArrayBuffer>;
  readonly stderr: Uint8Array<ArrayBuffer>;
}

export interface CommandSyncOptions {
  readonly args?: readonly string[];
  readonly cwd?: string;
  readonly env?: Readonly<Record<string, string>>;
  readonly clearEnv?: boolean;
  readonly stdin?: "null";
  readonly stdout?: "piped" | "null";
  readonly stderr?: "piped" | "null";
}

export interface CommandAsyncOptions {
  readonly args?: readonly string[];
  readonly cwd?: string;
  readonly env?: Readonly<Record<string, string>>;
  readonly clearEnv?: boolean;
  readonly stdin?: "piped" | "null";
  readonly stdout?: "piped" | "null";
  readonly stderr?: "piped" | "null";
  readonly input?: Uint8Array;
  readonly signal?: AbortSignal;
}

/** Snapshot of `process.env` omitting unset entries. */
export function envObject(): Record<string, string> {
  const out: Record<string, string> = {};
  for (const [key, value] of Object.entries(process.env)) {
    if (value !== undefined) out[key] = value;
  }
  return out;
}

/** Whether `error` is an `Error` carrying POSIX/Node error `code`. */
export function isErrorCode(error: unknown, code: string): boolean {
  return error instanceof Error && "code" in error && error.code === code;
}

/** Copy `bytes` into an unshared `ArrayBuffer`-backed `Uint8Array`. */
export function copyBytes(bytes: Uint8Array): Uint8Array<ArrayBuffer> {
  return new Uint8Array(bytes);
}

/** Merge `chunks` into a single `Uint8Array`. */
export function concatBytes(
  chunks: readonly Uint8Array[],
  totalLength?: number,
): Uint8Array<ArrayBuffer> {
  let total = totalLength ?? 0;
  if (totalLength === undefined) {
    for (const chunk of chunks) total += chunk.byteLength;
  }
  const out = new Uint8Array(total);
  let offset = 0;
  for (const chunk of chunks) {
    out.set(chunk, offset);
    offset += chunk.byteLength;
  }
  return out;
}

function resolveEnv(
  env: Readonly<Record<string, string>> | undefined,
  clearEnv: boolean | undefined,
): Record<string, string> | undefined {
  if (clearEnv) return env ? { ...env } : {};
  if (env) return { ...envObject(), ...env };
  return undefined;
}

/** Run `command` synchronously and capture its output. */
export function runCommandSync(
  command: string,
  options: CommandSyncOptions = {},
): CommandResult {
  const stdoutMode = options.stdout ?? "piped";
  const stderrMode = options.stderr ?? "piped";
  const result = spawnSync(command, options.args ? [...options.args] : [], {
    cwd: options.cwd,
    env: resolveEnv(options.env, options.clearEnv),
    stdio: [
      "ignore",
      stdoutMode === "piped" ? "pipe" : "ignore",
      stderrMode === "piped" ? "pipe" : "ignore",
    ],
    maxBuffer: Number.MAX_SAFE_INTEGER,
  });
  if (result.error) throw result.error;
  return {
    success: result.status === 0 && result.signal === null,
    code: result.status ?? 1,
    stdout: result.stdout ? copyBytes(result.stdout) : new Uint8Array(0),
    stderr: result.stderr ? copyBytes(result.stderr) : new Uint8Array(0),
  };
}

/** Run `command` asynchronously and capture its output. */
export function runCommand(
  command: string,
  options: CommandAsyncOptions = {},
): Promise<CommandResult> {
  return new Promise((resolve, reject) => {
    if (options.signal?.aborted) {
      reject(options.signal.reason);
      return;
    }
    const stdinMode = options.input !== undefined
      ? "piped"
      : (options.stdin ?? "null");
    const stdoutMode = options.stdout ?? "piped";
    const stderrMode = options.stderr ?? "piped";
    const child = spawn(command, options.args ? [...options.args] : [], {
      cwd: options.cwd,
      env: resolveEnv(options.env, options.clearEnv),
      stdio: [
        stdinMode === "piped" ? "pipe" : "ignore",
        stdoutMode === "piped" ? "pipe" : "ignore",
        stderrMode === "piped" ? "pipe" : "ignore",
      ],
      signal: options.signal,
    });
    const stdoutChunks: Uint8Array[] = [];
    const stderrChunks: Uint8Array[] = [];
    child.stdout?.on("data", (chunk: Uint8Array) => stdoutChunks.push(chunk));
    child.stderr?.on("data", (chunk: Uint8Array) => stderrChunks.push(chunk));
    let settled = false;
    let deferredAbortError: unknown;
    child.on("error", (error) => {
      if (settled) return;
      if (child.pid !== undefined && options.signal?.aborted) {
        deferredAbortError ??= options.signal.reason ?? error;
        child.stdout?.destroy();
        child.stderr?.destroy();
        return;
      }
      settled = true;
      reject(error);
    });
    child.on("close", (code, signal) => {
      if (settled) return;
      settled = true;
      if (deferredAbortError !== undefined) {
        reject(deferredAbortError);
        return;
      }
      resolve({
        success: code === 0 && signal === null,
        code: code ?? 1,
        stdout: concatBytes(stdoutChunks),
        stderr: concatBytes(stderrChunks),
      });
    });
    if (child.stdin) {
      child.stdin.on("error", () => {
        // Ignore broken pipes when the child exits before reading all input.
      });
      if (options.input !== undefined) {
        child.stdin.end(options.input);
      } else {
        child.stdin.end();
      }
    }
  });
}

function makePermissionError(candidate: string): Error {
  return Object.assign(
    new Error(`EACCES: permission denied, '${candidate}'`),
    { code: "EACCES" },
  );
}

function resolveExecutableSync(
  command: string,
  pathEnv: string = process.env.PATH ?? "/usr/bin:/bin",
  cwd?: string,
): string | null {
  if (command === "") return null;
  if (command.includes("/")) {
    const candidate = cwd && !command.startsWith("/")
      ? join(cwd, command)
      : command;
    try {
      const st = statSync(candidate);
      if (!st.isFile()) throw makePermissionError(command);
      accessSync(candidate, fsConstants.X_OK);
      return candidate;
    } catch (error) {
      if (isErrorCode(error, "ENOENT")) return null;
      throw error;
    }
  }
  let deferredError: unknown = null;
  for (const rawDir of pathEnv.split(delimiter)) {
    const baseDir = rawDir === "" ? (cwd ?? ".") : rawDir;
    const candidate = join(baseDir, command);
    let st;
    try {
      st = statSync(candidate);
    } catch {
      continue;
    }
    if (!st.isFile()) continue;
    try {
      accessSync(candidate, fsConstants.X_OK);
      return candidate.includes("/") ? candidate : `./${candidate}`;
    } catch (error) {
      deferredError ??= error;
    }
  }
  if (deferredError !== null) throw deferredError;
  return null;
}

/**
 * Start `command` in the background without waiting for it. Returns `false`
 * when `command` does not exist. Throws on other launch errors such as
 * `EACCES`.
 */
export function spawnUnreffed(
  command: string,
  args: readonly string[],
  options?: { cwd?: string; env?: Readonly<Record<string, string>> },
): boolean {
  const pathEnv = options?.env !== undefined
    ? (options.env.PATH ?? "/usr/bin:/bin")
    : (process.env.PATH ?? "/usr/bin:/bin");
  const executable = resolveExecutableSync(command, pathEnv, options?.cwd);
  if (executable === null) return false;
  const child = spawn(executable, [...args], {
    cwd: options?.cwd,
    env: options?.env ? { ...options.env } : undefined,
    stdio: "ignore",
  });
  child.on("error", () => {});
  child.unref();
  return true;
}

/** Create a new temporary directory and return its path. */
export function makeTempDirSync(
  options: { dir?: string; prefix?: string } = {},
): string {
  return mkdtempSync(
    join(options.dir ?? tmpdir(), options.prefix ?? "hixide-"),
  );
}

function tempFilePath(
  options: { dir?: string; prefix?: string; suffix?: string },
): string {
  return join(
    options.dir ?? tmpdir(),
    `${options.prefix ?? "hixide-"}${crypto.randomUUID()}${
      options.suffix ?? ""
    }`,
  );
}

/** Create a new empty temporary file exclusively and return its path. */
export function makeTempFileSync(
  options: { dir?: string; prefix?: string; suffix?: string } = {},
): string {
  const path = tempFilePath(options);
  const fd = openSync(
    path,
    fsConstants.O_CREAT | fsConstants.O_EXCL | fsConstants.O_RDWR,
    0o600,
  );
  closeSync(fd);
  return path;
}

/** Asynchronously create a new empty temporary file and return its path. */
export async function makeTempFile(
  options: { dir?: string; prefix?: string; suffix?: string } = {},
): Promise<string> {
  const path = tempFilePath(options);
  const handle = await openAsync(path, "wx+", 0o600);
  await handle.close();
  return path;
}

/**
 * Remove a file, symbolic link, or empty directory synchronously, or remove a
 * directory tree when `options.recursive` is true.
 */
export function removePathSync(
  path: string,
  options?: { recursive?: boolean },
): void {
  if (options?.recursive) {
    rmSync(path, { recursive: true });
    return;
  }
  if (lstatSync(path).isDirectory()) {
    rmdirSync(path);
  } else {
    unlinkSync(path);
  }
}

/**
 * Remove a file, symbolic link, or empty directory asynchronously, or remove a
 * directory tree when `options.recursive` is true.
 */
export async function removePath(
  path: string,
  options?: { recursive?: boolean },
): Promise<void> {
  if (options?.recursive) {
    await rm(path, { recursive: true });
    return;
  }
  if ((await lstat(path)).isDirectory()) {
    await rmdir(path);
  } else {
    await unlink(path);
  }
}
