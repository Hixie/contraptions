import {
  chmodSync,
  existsSync,
  mkdirSync,
  statSync,
  symlinkSync,
  writeFileSync,
} from "node:fs";
import { readFile } from "node:fs/promises";
import { join } from "node:path";
import process from "node:process";
import {
  afterEach,
  assert,
  assertEquals,
  assertNotEquals,
  assertRejects,
  assertThrows,
  beforeEach,
  describe,
  it,
  makeTempDirSync,
  makeTempFile,
  makeTempFileSync,
  removeSync,
} from "../../test-support.ts";
import {
  copyBytes,
  envObject,
  isErrorCode,
  removePath,
  removePathSync,
  runCommand,
  runCommandSync,
  spawnUnreffed,
} from "../../../src/util/process.ts";

describe("process helpers", () => {
  let dir = "";

  beforeEach(() => {
    dir = makeTempDirSync({ prefix: "hixide-proc-test-" });
  });

  afterEach(() => {
    removeSync(dir, { recursive: true });
  });

  it("snapshots defined environment entries and omits undefined keys", () => {
    const key = "HIXIDE_TEST_ENV_SNAPSHOT";
    const previous = process.env[key];
    try {
      process.env[key] = "";
      const withEmpty = envObject();
      assertEquals(withEmpty[key], "");

      delete process.env[key];
      const withoutKey = envObject();
      assertEquals(key in withoutKey, false);
    } finally {
      if (previous === undefined) delete process.env[key];
      else process.env[key] = previous;
    }
  });

  it("matches Error instances carrying a specific code and rejects non-matching values", () => {
    const enoent = Object.assign(new Error("missing"), { code: "ENOENT" });
    assertEquals(isErrorCode(enoent, "ENOENT"), true);
    assertEquals(isErrorCode(enoent, "EACCES"), false);
    assertEquals(isErrorCode(new Error("no code"), "ENOENT"), false);
    assertEquals(isErrorCode({ code: "ENOENT" }, "ENOENT"), false);
    assertEquals(isErrorCode(null, "ENOENT"), false);
    assertEquals(isErrorCode("ENOENT", "ENOENT"), false);
  });

  it("copies byte slices into an unshared ArrayBuffer", () => {
    const backing = new Uint8Array([9, 1, 2, 3, 9]);
    const view = backing.subarray(1, 4);
    const copied = copyBytes(view);
    assertEquals(copied, new Uint8Array([1, 2, 3]));
    assertEquals(copied.buffer.byteLength, 3);
    backing[2] = 99;
    assertEquals(copied[1], 2);
  });

  it("runs synchronous commands with piped or suppressed output and environment isolation", () => {
    const decoder = new TextDecoder();
    const ok = runCommandSync(process.execPath, {
      args: [
        "-e",
        "process.stdout.write(process.env.ONLY_THIS ?? 'none'); process.stderr.write('err');",
      ],
      env: { ONLY_THIS: "isolated" },
      clearEnv: true,
    });
    assertEquals(ok.success, true);
    assertEquals(ok.code, 0);
    assertEquals(decoder.decode(ok.stdout), "isolated");
    assertEquals(decoder.decode(ok.stderr), "err");

    const suppressed = runCommandSync(process.execPath, {
      args: ["-e", "process.stdout.write('out'); process.stderr.write('err'); process.exit(7);"],
      stdout: "null",
      stderr: "null",
    });
    assertEquals(suppressed.success, false);
    assertEquals(suppressed.code, 7);
    assertEquals(suppressed.stdout.byteLength, 0);
    assertEquals(suppressed.stderr.byteLength, 0);

    assertThrows(() => runCommandSync(join(dir, "does-not-exist")));
  });

  it("runs asynchronous commands with stdin input and honors AbortSignal", async () => {
    const decoder = new TextDecoder();
    const echoed = await runCommand(process.execPath, {
      args: [
        "-e",
        "const chunks=[]; process.stdin.on('data',c=>chunks.push(c)); process.stdin.on('end',()=>process.stdout.write(Buffer.concat(chunks)));",
      ],
      input: new TextEncoder().encode("hello stdin"),
    });
    assertEquals(echoed.success, true);
    assertEquals(decoder.decode(echoed.stdout), "hello stdin");

    const failed = await runCommand(process.execPath, {
      args: ["-e", "process.stderr.write('bad'); process.exit(3);"],
      stdin: "piped",
    });
    assertEquals(failed.success, false);
    assertEquals(failed.code, 3);
    assertEquals(decoder.decode(failed.stderr), "bad");

    const brokenStdin = await runCommand(process.execPath, {
      args: ["-e", "process.exit(0);"],
      input: new Uint8Array(2 * 1024 * 1024),
    });
    assertEquals(brokenStdin.code, 0);

    const preAborted = new AbortController();
    preAborted.abort(new Error("already cancelled"));
    await assertRejects(
      () => runCommand(process.execPath, { args: ["-e", ""], signal: preAborted.signal }),
      "already cancelled",
    );

    await assertRejects(() => runCommand(join(dir, "missing-async-binary")));

    // Aborting a live child waits until the child process has exited before settling.
    const readyFifo = join(dir, "abort-ready.fifo");
    assertEquals(runCommandSync("mkfifo", { args: [readyFifo] }).success, true);
    const liveAbort = new AbortController();
    const childPromise = runCommand(process.execPath, {
      args: [
        "-e",
        'const fs = require("node:fs"); fs.writeFileSync(process.argv[1], "up"); setInterval(() => {}, 1000);',
        readyFifo,
      ],
      signal: liveAbort.signal,
    });
    assertEquals(await readFile(readyFifo, "utf8"), "up");
    liveAbort.abort(new Error("stop child"));
    await assertRejects(() => childPromise);
  });

  it("spawns background executables, returns false for missing binaries, and throws EACCES for non-executables", async () => {
    assertEquals(spawnUnreffed("", []), false);
    assertEquals(spawnUnreffed(join(dir, "no-such-tool"), []), false);

    const nonExec = join(dir, "not-executable");
    writeFileSync(nonExec, "#!/bin/sh\nexit 0\n", { mode: 0o644 });
    chmodSync(nonExec, 0o644);
    assertThrows(() => spawnUnreffed(nonExec, []), Error, "EACCES");

    const fifo = join(dir, "done.fifo");
    const mkfifo = runCommandSync("mkfifo", { args: [fifo] });
    assertEquals(mkfifo.success, true);

    const script = join(dir, "notify.sh");
    writeFileSync(script, '#!/bin/sh\nprintf "ran:%s" "$1" > "$2"\n', { mode: 0o755 });
    chmodSync(script, 0o755);

    const pendingRead = readFile(fifo, "utf8");
    assertEquals(spawnUnreffed(script, ["arg1", fifo]), true);
    assertEquals(await pendingRead, "ran:arg1");

    const pathA = join(dir, "path-a");
    const pathB = join(dir, "path-b");
    mkdirSync(pathA);
    mkdirSync(pathB);
    const badOnPath = join(pathA, "my-bg-tool");
    writeFileSync(badOnPath, "#!/bin/sh\nexit 0\n", { mode: 0o644 });
    chmodSync(badOnPath, 0o644);

    const oldPath = process.env.PATH;
    try {
      process.env.PATH = `:${pathA}:${pathB}`;
      assertEquals(spawnUnreffed("totally-absent-bg-tool", []), false);
      assertThrows(() => spawnUnreffed("my-bg-tool", []), Error, "EACCES");

      const goodOnPath = join(pathB, "my-bg-tool");
      writeFileSync(goodOnPath, '#!/bin/sh\nprintf "path:%s" "$1" > "$2"\n', {
        mode: 0o755,
      });
      chmodSync(goodOnPath, 0o755);
      const pendingPathRead = readFile(fifo, "utf8");
      assertEquals(spawnUnreffed("my-bg-tool", ["ok", fifo]), true);
      assertEquals(await pendingPathRead, "path:ok");
      // A directory on PATH sharing the command name is skipped rather than treated as EACCES.
      mkdirSync(join(pathA, "dir-collision-tool"));
      assertEquals(spawnUnreffed("dir-collision-tool", []), false);
    } finally {
      process.env.PATH = oldPath;
    }
  });

  it("creates exclusive 0600 temporary files honoring dir, prefix, and suffix", async () => {
    const syncFile = makeTempFileSync({ dir, prefix: "pre-", suffix: ".ts" });
    const asyncFile = await makeTempFile({ dir, prefix: "pre-", suffix: ".md" });
    assertNotEquals(syncFile, asyncFile);
    assert(syncFile.startsWith(join(dir, "pre-")));
    assert(syncFile.endsWith(".ts"));
    assert(asyncFile.startsWith(join(dir, "pre-")));
    assert(asyncFile.endsWith(".md"));
    assertEquals(statSync(syncFile).mode & 0o777, 0o600);
    assertEquals(statSync(asyncFile).mode & 0o777, 0o600);
  });

  it("removes files, symlinks to directories, empty directories, and recursive trees", async () => {
    const emptySync = join(dir, "empty-sync");
    mkdirSync(emptySync);
    removePathSync(emptySync);
    assertEquals(existsSync(emptySync), false);

    const emptyAsync = join(dir, "empty-async");
    mkdirSync(emptyAsync);
    await removePath(emptyAsync);
    assertEquals(existsSync(emptyAsync), false);

    const targetDir = join(dir, "target-dir");
    mkdirSync(targetDir);
    writeFileSync(join(targetDir, "keep.txt"), "kept");
    const link = join(dir, "dir-link");
    symlinkSync(targetDir, link);
    removePathSync(link);
    assertEquals(existsSync(link), false);
    assertEquals(existsSync(join(targetDir, "keep.txt")), true);

    assertThrows(() => removePathSync(targetDir));
    await assertRejects(() => removePath(targetDir));

    const plainFile = join(dir, "plain-async.txt");
    writeFileSync(plainFile, "hello");
    await removePath(plainFile);
    assertEquals(existsSync(plainFile), false);

    await removePath(targetDir, { recursive: true });
    assertEquals(existsSync(targetDir), false);
  });
});
