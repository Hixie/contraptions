/**
 * Coverage gate for the `hixide` command's catch block: the path that
 * re-throws an unexpected, non-`ViewError` error (cli.ts).
 *
 * A `ViewError` is printed plainly and exits 1; anything else is re-thrown so
 * the CLI surfaces it with a stack trace. The cases below feed a file argument
 * that `readTextFile` rejects with a `PosixErrors.NotFound` (a missing
 * path) or a read failure (a directory passed as a file), neither of which is a
 * `ViewError`, so the action's catch re-throws and the subprocess exits
 * non-zero with the raw error on stderr. Each runs the real CLI as a
 * subprocess, like the other `hixide` command tests.
 */

import { argv, assert, assertEquals, makeTempDirSync, removeSync, runHixide as cf, test } from "./test-support.ts";
test("hixide re-throws a missing-file read error (not a ViewError)", async () => {
  const dir = makeTempDirSync();
  try {
    const missing = `${dir}/does-not-exist-xyz123.ts`;
    const { code, stderr } = await cf(argv`--plain ${missing}`);
    // The catch block's `throw error;` propagates the ENOENT; the CLI exits 1.
    assertEquals(code, 1);
    const text = stderr.join("\n");
    // The re-thrown error is the raw read failure, not the plain ViewError text,
    // and it names the file that was asked for.
    assert(text.includes("ENOENT:") && text.includes(missing), text);
  } finally {
    removeSync(dir, { recursive: true });
  }
});

test("hixide re-throws when the file argument is a directory", async () => {
  const dir = makeTempDirSync();
  try {
    // Reading a directory as text fails with a non-ViewError, taking the same
    // re-throw branch as a missing file.
    const { code, stderr } = await cf(argv`--plain ${dir}`);
    assertEquals(code, 1);
    const text = stderr.join("\n");
    // Not the empty/no-input ViewError message — a raw read failure.
    assert(
      !text.toLowerCase().includes("no input"),
      text,
    );
    assert(text.includes("EISDIR:"), text);
  } finally {
    removeSync(dir, { recursive: true });
  }
});
