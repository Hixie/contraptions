/**
 * The real {@link realFileGateway}: a thin port over Deno's filesystem used by
 * the `hixide` file picker. These tests drive it against a temp directory on
 * the actual disk so every branch — successful reads, the catch arms when a
 * path does not exist, and the symlink-resolving directory check — runs.
 */

import { PosixErrors, assert, assertEquals, describe, expect, it, makeTempDir, remove, removeSync, runCommand, test, writeTextFileSync } from "./test-support.ts";
import {
  mkdirSync,
  statSync,
  symlinkSync,
  writeFileSync,
} from "node:fs";
import { join } from "node:path";
import process from "node:process";
import {
  _internal,
  type FileGatewayIo,
  realFileGateway,
} from "../src/filegateway.ts";
import { MAX_BINARY_VIEW_BYTES } from "../src/languages/binary/binary.ts";
import { pythonLanguage } from "../src/languages/python/language.ts";
import { isErrorCode } from "../src/util/process.ts";

// These cases color Python through its synchronous entry points, which show
// plain text until its parser has loaded.
await pythonLanguage.prepare!();

/** Make a fresh temp directory and ensure it is removed after `fn` runs. */
async function withTempDir(
  fn: (dir: string) => void | Promise<void>,
): Promise<void> {
  const dir = await makeTempDir({ prefix: "cf-filegateway-" });
  try {
    await fn(dir);
  } finally {
    await remove(dir, { recursive: true });
  }
}

function removeIfPresent(path: string): void {
  try {
    removeSync(path);
  } catch (error) {
    if (!isErrorCode(error, "ENOENT")) throw error;
  }
}

test("realFileGateway.cwd: returns the process working directory", () => {
  const gw = realFileGateway();
  assertEquals(gw.cwd(), process.cwd());
});

test("realFileGateway.cwd: falls back to '.' when cwd throws", () => {
  const gw = realFileGateway({
    ..._internal.defaultFileGatewayIo,
    cwd: () => {
      throw new Error("read access denied");
    },
  });
  assertEquals(gw.cwd(), ".");
});

test("realFileGateway.list: reads a directory's entries with isDir flags", async () => {
  await withTempDir((dir) => {
    mkdirSync(join(dir, "sub"));
    writeTextFileSync(join(dir, "a.ts"), "const a = 1;\n");

    const gw = realFileGateway();
    const entries = gw.list(dir);
    assert(entries !== null, "directory should be readable");
    const byName = new Map(entries!.map((e) => [e.name, e.isDir]));
    assertEquals(byName.get("sub"), true, "plain directory is a dir");
    assertEquals(byName.get("a.ts"), false, "plain file is not a dir");
  });
});

test("realFileGateway.list: returns null when the directory cannot be read", () => {
  const gw = realFileGateway();
  const missing = join(process.cwd(), "definitely-not-a-real-dir-xyz-12345");
  assertEquals(gw.list(missing), null);
});

test("realFileGateway.list: a symlink to a directory is reported as a dir", async () => {
  await withTempDir((dir) => {
    mkdirSync(join(dir, "realdir"));
    symlinkSync(join(dir, "realdir"), join(dir, "dirlink"));

    const gw = realFileGateway();
    const entries = gw.list(dir);
    assert(entries !== null);
    const byName = new Map(entries!.map((e) => [e.name, e.isDir]));
    assertEquals(
      byName.get("dirlink"),
      true,
      "symlink resolving to a directory is offered as a directory",
    );
  });
});

test("realFileGateway.list: a symlink to a file is not a dir", async () => {
  await withTempDir((dir) => {
    writeTextFileSync(join(dir, "target.ts"), "const x = 1;\n");
    symlinkSync(join(dir, "target.ts"), join(dir, "filelink"));

    const gw = realFileGateway();
    const entries = gw.list(dir);
    assert(entries !== null);
    const byName = new Map(entries!.map((e) => [e.name, e.isDir]));
    assertEquals(
      byName.get("filelink"),
      false,
      "symlink resolving to a file is not a directory",
    );
  });
});

test("realFileGateway.list: a broken symlink is not a dir", async () => {
  await withTempDir((dir) => {
    symlinkSync(join(dir, "nonexistent-target"), join(dir, "broken"));

    const gw = realFileGateway();
    const entries = gw.list(dir);
    assert(entries !== null);
    const byName = new Map(entries!.map((e) => [e.name, e.isDir]));
    assertEquals(
      byName.get("broken"),
      false,
      "a dangling symlink cannot be a directory",
    );
  });
});

test("realFileGateway.open: reads a file into an editable source and its text", async () => {
  await withTempDir((dir) => {
    const path = join(dir, "doc.ts");
    const contents = "export const greeting = 'hi';\n";
    writeTextFileSync(path, contents);

    const gw = realFileGateway();
    const opened = gw.open(path);
    assert(opened !== null, "an existing file opens");
    assertEquals(opened!.text, contents);
    assertEquals(opened!.source.editable, true);
    assertEquals(opened!.source.path, path);
    assertEquals(opened!.source.label, "doc.ts");
  });
});

test("realFileGateway.open: keeps shebang selection in the editable source", async () => {
  await withTempDir((dir) => {
    const path = join(dir, "greet");
    const contents = "#!/usr/bin/env python3\ndef greet():\n    return 'hi'\n";
    writeTextFileSync(path, contents);

    const opened = realFileGateway().open(path);
    assert(opened !== null);
    assert(
      opened.source.parse(contents).lines.flatMap((line) => line.spans).some(
        (span) => span.cls === "storageKeyword" && span.text === "def",
      ),
      "the editable source retains Python selection",
    );
  });
});

describe("realFileGateway.open() buffered input", () => {
  const portableIt = process.platform === "win32" ? it.skip : it;

  it("reads an empty regular file", async () => {
    await withTempDir((dir) => {
      const path = join(dir, "empty.txt");
      writeFileSync(path, new Uint8Array());

      const opened = realFileGateway().open(path);

      assert(opened !== null);
      expect(opened.text).toBe("");
      expect(opened.source.editable).toBe(true);
    });
  });

  it("preserves binary bytes in a read-only source", async () => {
    await withTempDir((dir) => {
      const path = join(dir, "payload.data");
      const bytes = new Uint8Array([0x41, 0x00, 0xff]);
      writeFileSync(path, bytes);

      const opened = realFileGateway().open(path);
      assert(opened !== null);
      expect(
        [...opened.text].map((value) => value.charCodeAt(0)),
      ).toEqual([...bytes]);
      expect(opened.source.editable).toBe(false);
      expect(opened.source.defaultViewMode).toBe("rendered");
      const source = opened.source.parse(opened.text);
      assert(opened.source.render?.(source).lines[0].text.endsWith("|A␀␦|"));
    });
  });

  it("bounds a large binary preview", async () => {
    await withTempDir((dir) => {
      const path = join(dir, "asset.png");
      writeFileSync(
        path,
        new Uint8Array(MAX_BINARY_VIEW_BYTES + 16).fill(0x41),
      );

      const opened = realFileGateway().open(path);
      assert(opened !== null);
      expect(opened.text.length).toBe(MAX_BINARY_VIEW_BYTES);
      const rendered = opened.source.render?.(opened.source.parse(opened.text));
      assert(rendered?.lines.at(-2)?.text.includes("16 bytes omitted"));
      expect(rendered?.lines.at(-1)?.text).toBe("00040010");
    });
  });

  it("spools and restores large text files", async () => {
    await withTempDir((dir) => {
      const path = join(dir, "large.data");
      const bytes = new Uint8Array(
        MAX_BINARY_VIEW_BYTES + 2 * 64 * 1024,
      ).fill(0x41);
      writeFileSync(path, bytes);

      let spoolPath: string | undefined;
      try {
        const io: FileGatewayIo = {
          ..._internal.defaultFileGatewayIo,
          makeTempFileSync: (options) => {
            spoolPath = _internal.defaultFileGatewayIo.makeTempFileSync(
              options,
            );
            return spoolPath;
          },
          openSpoolSync: (candidate) => {
            const handle = _internal.defaultFileGatewayIo.openSpoolSync(
              candidate,
            );
            return {
              ...handle,
              writeSync: (data: Uint8Array) =>
                handle.writeSync(
                  data.subarray(0, Math.max(1, data.length - 1)),
                ),
            };
          },
        };

        const opened = realFileGateway(io).open(path);

        assert(opened !== null);
        expect(opened.text.length).toBe(bytes.length);
        expect(opened.text).toBe("A".repeat(bytes.length));
        expect(opened.source.editable).toBe(true);
        assert(spoolPath !== undefined);
        expect(() => statSync(spoolPath!)).toThrow(PosixErrors.NotFound);
      } finally {
        if (spoolPath !== undefined) {
          removeIfPresent(spoolPath);
        }
      }
    });
  });

  it("detects truncated UTF-8 at EOF", async () => {
    await withTempDir((dir) => {
      const path = join(dir, "truncated.data");
      const bytes = new Uint8Array([0x41, 0xe2]);
      writeFileSync(path, bytes);

      const opened = realFileGateway().open(path);

      assert(opened !== null);
      expect(opened.source.editable).toBe(false);
      expect(
        [...opened.text].map((value) => value.charCodeAt(0)),
      ).toEqual([...bytes]);
    });
  });

  it("removes a spool whose open fails", async () => {
    await withTempDir((dir) => {
      const path = join(dir, "large.data");
      writeFileSync(
        path,
        new Uint8Array(MAX_BINARY_VIEW_BYTES + 1).fill(0x41),
      );
      let spoolPath: string | undefined;
      try {
        const io: FileGatewayIo = {
          ..._internal.defaultFileGatewayIo,
          makeTempFileSync: (options) => {
            spoolPath = _internal.defaultFileGatewayIo.makeTempFileSync(
              options,
            );
            return spoolPath;
          },
          openSpoolSync: () => {
            throw new Error("spool open failed");
          },
        };

        expect(realFileGateway(io).open(path)).toBe(null);
        assert(spoolPath !== undefined);
        expect(() => statSync(spoolPath!)).toThrow(PosixErrors.NotFound);
      } finally {
        if (spoolPath !== undefined) {
          removeIfPresent(spoolPath);
        }
      }
    });
  });

  it("rejects a spool writer that makes no progress", async () => {
    await withTempDir((dir) => {
      const path = join(dir, "large.data");
      writeFileSync(
        path,
        new Uint8Array(MAX_BINARY_VIEW_BYTES + 1).fill(0x41),
      );
      let closeCalls = 0;
      let spoolPath: string | undefined;
      try {
        const io: FileGatewayIo = {
          ..._internal.defaultFileGatewayIo,
          makeTempFileSync: (options) => {
            spoolPath = _internal.defaultFileGatewayIo.makeTempFileSync(
              options,
            );
            return spoolPath;
          },
          openSpoolSync: (candidate) => {
            const handle = _internal.defaultFileGatewayIo.openSpoolSync(
              candidate,
            );
            return {
              ...handle,
              writeSync: () => 0,
              close: () => {
                closeCalls++;
                handle.close();
              },
            };
          },
        };

        expect(realFileGateway(io).open(path)).toBe(null);
        expect(closeCalls).toBe(1);
        assert(spoolPath !== undefined);
        expect(() => statSync(spoolPath!)).toThrow(PosixErrors.NotFound);
      } finally {
        if (spoolPath !== undefined) {
          removeIfPresent(spoolPath);
        }
      }
    });
  });

  it("rejects a premature spool EOF", async () => {
    await withTempDir((dir) => {
      const path = join(dir, "large.data");
      writeFileSync(
        path,
        new Uint8Array(MAX_BINARY_VIEW_BYTES + 1).fill(0x41),
      );
      let closeCalls = 0;
      let spoolPath: string | undefined;
      try {
        const io: FileGatewayIo = {
          ..._internal.defaultFileGatewayIo,
          makeTempFileSync: (options) => {
            spoolPath = _internal.defaultFileGatewayIo.makeTempFileSync(
              options,
            );
            return spoolPath;
          },
          openSpoolSync: (candidate) => {
            const handle = _internal.defaultFileGatewayIo.openSpoolSync(
              candidate,
            );
            return {
              ...handle,
              readSync: () => null,
              close: () => {
                closeCalls++;
                handle.close();
              },
            };
          },
        };

        expect(realFileGateway(io).open(path)).toBe(null);
        expect(closeCalls).toBe(1);
        assert(spoolPath !== undefined);
        expect(() => statSync(spoolPath!)).toThrow(PosixErrors.NotFound);
      } finally {
        if (spoolPath !== undefined) {
          removeIfPresent(spoolPath);
        }
      }
    });
  });

  portableIt("rejects a FIFO without waiting for a writer", async () => {
    await withTempDir(async (dir) => {
      const path = join(dir, "events");
      const created = await runCommand("mkfifo", { args: [path] });
      expect(created.success).toBe(true);
      expect(realFileGateway().open(path)).toBe(null);
    });
  });
});

test("realFileGateway.open: returns null when the file cannot be read", () => {
  const gw = realFileGateway();
  const missing = join(
    process.cwd(),
    "definitely-not-a-real-file-xyz-12345.ts",
  );
  assertEquals(gw.open(missing), null);
});

test("realFileGateway.join: joins and normalizes a directory and segment", () => {
  const gw = realFileGateway();
  assertEquals(gw.join("/work", "a.ts"), join("/work", "a.ts"));
  assertEquals(gw.join("/work/sub", ".."), join("/work/sub", ".."));
});

test("realFileGateway.parent: returns the parent directory", () => {
  const gw = realFileGateway();
  assertEquals(gw.parent("/work/sub/a.ts"), "/work/sub");
});

test("realFileGateway.base: returns the final path segment", () => {
  const gw = realFileGateway();
  assertEquals(gw.base("/work/sub/a.ts"), "a.ts");
});
