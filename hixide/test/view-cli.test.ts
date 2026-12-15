/**
 * End-to-end coverage of the `hixide` command and its non-interactive entry
 * (mod.ts). Each case runs the real CLI as a subprocess: with stdout piped the
 * viewer prints the colorized text and exits, like `less` when redirected, so
 * these exercise the command wiring, argument handling, input reading and the
 * print path without a terminal.
 */

import { writeFileSync } from "node:fs";
import { join } from "node:path";
import { argv, assert, assertEquals, describe, expect, it, makeTempDirSync, removeSync, runHixide as cf, runHixideBytes, test, writeTextFileSync } from "./test-support.ts";
import { MAX_BINARY_VIEW_BYTES } from "../src/languages/binary/binary.ts";

const SRC = "export const x = pattern(() => ({ value: 1 }));\nconst y = x;\n";
const DIFF = `diff --git a/m.ts b/m.ts
index 0000000..1111111 100644
--- a/m.ts
+++ b/m.ts
@@ -1,2 +1,2 @@
-const old = 1;
+const next = 2;
 const ctx = next;
`;

import type { CommandResult } from "../src/util/process.ts";

function runViewForBytes(args: string[]): Promise<CommandResult> {
  return runHixideBytes(args);
}

test("hixide --plain prints colorized source and exits 0", async () => {
  const { code, stdout } = await cf(argv`--plain`, { stdin: SRC });
  assertEquals(code, 0);
  assert(stdout.join("\n").includes("pattern"), stdout.join("\n"));
});

test("hixide --plain --color never prints without escapes", async () => {
  const { code, stdout } = await cf(argv`--plain --color never`, {
    stdin: SRC,
  });
  assertEquals(code, 0);
  assert(!stdout.join("\n").includes("\x1b["), "no ANSI escapes");
});

test("hixide --plain --color always emits escapes", async () => {
  const { code, stdout } = await cf(argv`--plain --color always`, {
    stdin: SRC,
  });
  assertEquals(code, 0);
  assert(stdout.join("\n").includes("\x1b["), "has ANSI escapes");
});

test("hixide --plain --line-numbers exits 0", async () => {
  const { code } = await cf(argv`--plain --line-numbers`, { stdin: SRC });
  assertEquals(code, 0);
});

test("hixide --plain --line-numbers prefixes lines with numbers", async () => {
  const { code, stdout } = await cf(
    argv`--plain --line-numbers --color never`,
    { stdin: SRC },
  );
  assertEquals(code, 0);
  // The two source lines are printed with a right-aligned line-number gutter.
  assert(
    stdout.some((line) => /^\s*1 export const x = pattern/.test(line)),
    stdout.join("\n"),
  );
  assert(
    stdout.some((line) => /^\s*2 const y = x;/.test(line)),
    stdout.join("\n"),
  );
});

describe("hixide byte-preserving output", () => {
  it("preserves a UTF-8 BOM when formatting redirected text", async () => {
    const dir = makeTempDirSync();
    try {
      const path = join(dir, "value.txt");
      const bom = new Uint8Array([0xef, 0xbb, 0xbf]);
      writeFileSync(
        path,
        new Uint8Array([...bom, ...new TextEncoder().encode("value\n")]),
      );
      const result = await runViewForBytes([
        "--plain",
        "--line-numbers",
        "--color",
        "never",
        path,
      ]);

      expect(result.code, new TextDecoder().decode(result.stderr)).toBe(0);
      expect(result.stdout).toEqual(
        new Uint8Array([
          ...bom,
          ...new TextEncoder().encode("  1 value\n  2 "),
        ]),
      );
    } finally {
      removeSync(dir, { recursive: true });
    }
  });
});

test("hixide --plain without --line-numbers has no number gutter", async () => {
  const { code, stdout } = await cf(argv`--plain --color never`, {
    stdin: SRC,
  });
  assertEquals(code, 0);
  assert(
    stdout.some((line) => /^export const x = pattern/.test(line)),
    stdout.join("\n"),
  );
});

test("hixide --plain --diff renders a forced diff", async () => {
  const { code, stdout } = await cf(argv`--plain --diff`, { stdin: DIFF });
  assertEquals(code, 0);
  assert(stdout.join("\n").includes("next"), stdout.join("\n"));
});

test("hixide --plain auto-detects a diff", async () => {
  const { code, stdout } = await cf(argv`--plain`, { stdin: DIFF });
  assertEquals(code, 0);
  assert(stdout.join("\n").includes("next"));
});

test("hixide --plain --no-diff is accepted and views a diff as source", async () => {
  const { code } = await cf(argv`--plain --no-diff`, { stdin: DIFF });
  assertEquals(code, 0);
});

test("hixide --filename selects piped source by its virtual name", async () => {
  const source = "# Title with **weight**\n";
  const { code, stdout } = await cf(
    argv`--plain --rendered --color never --filename notes.md`,
    { stdin: source },
  );
  assertEquals(code, 0);
  assertEquals(stdout, ["Title with weight"]);
});

test("hixide --language aliases override a piped virtual filename", async () => {
  const source = "# Title with **weight**\n";
  const { code, stdout } = await cf(
    argv`--plain --rendered --color never --language md --filename notes.txt`,
    { stdin: source },
  );
  assertEquals(code, 0);
  assertEquals(stdout, ["Title with weight"]);
});

describe("hixide binary input", () => {
  it("renders piped bytes as a hex dump for `--language binary`", async () => {
    const { code, stdout } = await cf(
      argv`--plain --color never --language binary`,
      { stdin: new Uint8Array([0x41, 0x00, 0xff]) },
    );

    expect(code).toBe(0);
    expect(stdout.length).toBe(2);
    expect(stdout[0].startsWith("00000000  41 00 ff")).toBe(true);
    expect(stdout[0].endsWith("|A␀␦|")).toBe(true);
    expect(stdout[1]).toBe("00000003");
  });

  it("detects binary content and binary virtual filenames", async () => {
    for (
      const [command, input] of [
        [argv`--plain --color never`, new Uint8Array([0xff])],
        [
          argv`--plain --color never --filename asset.png`,
          new TextEncoder().encode("PNG"),
        ],
      ] as const
    ) {
      const { code, stdout } = await cf(command, { stdin: input });
      expect(code).toBe(0);
      expect(stdout[0].startsWith("00000000")).toBe(true);
    }
  });

  it("streams a complete large binary file in plain mode", async () => {
    const dir = makeTempDirSync();
    try {
      const file = `${dir}/large.png`;
      writeFileSync(
        file,
        new Uint8Array(MAX_BINARY_VIEW_BYTES + 16).fill(0x41),
      );
      const { code, stdout } = await cf(
        argv`--plain --color never ${file}`,
      );

      expect(code).toBe(0);
      expect(stdout.length).toBe(MAX_BINARY_VIEW_BYTES / 16 + 2);
      expect(stdout.at(-1)).toBe("00040010");
      expect(stdout.some((line) => line.includes("omitted"))).toBe(false);
    } finally {
      removeSync(dir, { recursive: true });
    }
  });

  it("detects and streams a large unknown binary file in plain mode", async () => {
    const dir = makeTempDirSync();
    try {
      const file = `${dir}/large.data`;
      const bytes = new Uint8Array(MAX_BINARY_VIEW_BYTES + 16).fill(0x41);
      bytes[0] = 0xff;
      writeFileSync(file, bytes);
      const { code, stdout } = await cf(
        argv`--plain --color never ${file}`,
      );

      expect(code).toBe(0);
      expect(stdout.length).toBe(MAX_BINARY_VIEW_BYTES / 16 + 2);
      expect(stdout[0].startsWith("00000000  ff 41")).toBe(true);
      expect(stdout.at(-1)).toBe("00040010");
      expect(stdout.some((line) => line.includes("omitted"))).toBe(false);
    } finally {
      removeSync(dir, { recursive: true });
    }
  });

  it("lets explicit text decoding override a binary virtual filename", async () => {
    const { code, stdout } = await cf(
      argv`--plain --color never --language plain-text --filename asset.png`,
      { stdin: "PNG\n" },
    );

    expect(code).toBe(0);
    expect(stdout).toEqual(["PNG"]);
  });

  it("reports bytes that the selected text decoder rejects", async () => {
    const { code, stderr } = await cf(
      argv`--plain --language plain-text`,
      { stdin: new Uint8Array([0xff]) },
    );

    expect(code).toBe(1);
    expect(stderr.join("\n")).toContain("cannot be decoded as utf-8");
  });
});

test("hixide rejects an unknown --language", async () => {
  const { code, stderr } = await cf(argv`--plain --language ruby`, {
    stdin: SRC,
  });
  assertEquals(code, 1);
  assert(
    stderr.join("\n").includes('unknown language "ruby"'),
    stderr.join("\n"),
  );
  assert(stderr.join("\n").includes("python"), stderr.join("\n"));
});

test("hixide rejects source selection combined with forced diff mode", async () => {
  for (
    const selector of [
      argv`--language plain-text`,
      argv`--filename virtual.ts`,
    ]
  ) {
    const { code, stderr } = await cf(
      argv`--plain --diff ${selector}`,
      { stdin: DIFF },
    );
    assertEquals(code, 1);
    assert(
      stderr.join("\n").includes(
        "--diff cannot be combined with --language or --filename",
      ),
      stderr.join("\n"),
    );
  }
});

test("hixide rejects an invalid --color", async () => {
  const { code, stderr } = await cf(argv`--plain --color bogus`, {
    stdin: SRC,
  });
  assertEquals(code, 1);
  assert(stderr.join("\n").toLowerCase().includes("color"), stderr.join("\n"));
});

test("hixide reports empty piped input", async () => {
  const { code, stderr } = await cf(argv`--plain`, { stdin: "" });
  assertEquals(code, 1);
  assert(
    stderr.join("\n").toLowerCase().includes("no input"),
    stderr.join("\n"),
  );
});

test("hixide reads and prints a file argument", async () => {
  const dir = makeTempDirSync();
  try {
    const file = `${dir}/transformed.ts`;
    writeTextFileSync(file, SRC);
    const { code, stdout } = await cf(argv`--plain ${file}`);
    assertEquals(code, 0);
    assert(stdout.join("\n").includes("pattern"));
  } finally {
    removeSync(dir, { recursive: true });
  }
});

describe("hixide redirected byte output", () => {
  it("preserves a UTF-8 BOM in redirected source output", async () => {
    const dir = makeTempDirSync();
    try {
      const path = join(dir, "bom.txt");
      const bytes = new Uint8Array([0xef, 0xbb, 0xbf, 0x68, 0x69, 0x0a]);
      writeFileSync(path, bytes);
      const result = await runViewForBytes([
        "--plain",
        "--color",
        "never",
        path,
      ]);
      expect(result.code).toBe(0);
      expect(result.stdout).toEqual(bytes);
    } finally {
      removeSync(dir, { recursive: true });
    }
  });
});

test("hixide rejects piped-input overrides with a file argument", async () => {
  const dir = makeTempDirSync();
  try {
    const file = `${dir}/source.txt`;
    writeTextFileSync(file, SRC);
    const { code, stderr } = await cf(
      argv`--plain --language typescript ${file}`,
    );
    assertEquals(code, 1);
    assert(
      stderr.join("\n").includes("cannot be used with a file argument"),
      stderr.join("\n"),
    );
  } finally {
    removeSync(dir, { recursive: true });
  }
});

test("hixide --rendered formats a named Markdown file", async () => {
  const dir = makeTempDirSync();
  try {
    const file = `${dir}/notes.md`;
    writeTextFileSync(file, "# Title with **weight**\n");
    const { code, stdout } = await cf(
      argv`--plain --rendered --color never ${file}`,
    );
    assertEquals(code, 0);
    assert(stdout.includes("Title with weight"), stdout.join("\n"));
    assert(!stdout.join("\n").includes("# Title"), stdout.join("\n"));
  } finally {
    removeSync(dir, { recursive: true });
  }
});

test("hixide reports an empty file argument", async () => {
  const dir = makeTempDirSync();
  try {
    const file = `${dir}/empty.ts`;
    writeTextFileSync(file, "   \n\n");
    const { code, stderr } = await cf(argv`--plain ${file}`);
    assertEquals(code, 1);
    assert(
      stderr.join("\n").toLowerCase().includes("empty"),
      stderr.join("\n"),
    );
  } finally {
    removeSync(dir, { recursive: true });
  }
});

describe("hixide known binary files", () => {
  it("accepts an empty known binary file", async () => {
    const dir = makeTempDirSync();
    try {
      const file = `${dir}/empty.png`;
      writeFileSync(file, new Uint8Array());
      const { code, stdout } = await cf(
        argv`--plain --color never ${file}`,
      );
      expect(code).toBe(0);
      expect(stdout).toEqual(["00000000"]);
    } finally {
      removeSync(dir, { recursive: true });
    }
  });
});

describe("hixide CLI flags and validation", () => {
  it("prints usage and options on --help and -h and exits 0", async () => {
    for (const flag of ["--help", "-h"]) {
      const { code, stdout, stderr } = await cf([flag]);
      expect(code).toBe(0);
      expect(stderr).toEqual([]);
      expect(stdout[0]).toBe("Usage: hixide [options] [file]");
      expect(stdout.some((line) => line.includes("--rendered"))).toBe(true);
    }
  });

  it("rejects unknown flags, invalid --color values, and extra positional arguments", async () => {
    const unknown = await cf(["--not-a-real-flag"], { stdin: SRC });
    expect(unknown.code).toBe(1);
    expect(unknown.stderr.join("\n")).toContain("--not-a-real-flag");

    const negatedPlain = await cf(["--no-plain"], { stdin: SRC });
    expect(negatedPlain.code).toBe(1);
    expect(negatedPlain.stderr.join("\n")).toContain("--no-plain");

    const badColor = await cf(["--plain", "--color", "rainbow"], { stdin: SRC });
    expect(badColor.code).toBe(1);
    expect(badColor.stderr.join("\n")).toContain(
      '--color must be always, auto, or never (got "rainbow")',
    );

    const extraArgs = await cf(["--plain", "a.ts", "b.ts"]);
    expect(extraArgs.code).toBe(1);
    expect(extraArgs.stderr.join("\n")).toContain("Too many arguments: b.ts");
  });

  it("lets the last of --diff and --no-diff win when both are supplied", async () => {
    const noDiffLast = await cf(
      argv`--plain --color always --diff --no-diff`,
      { stdin: DIFF },
    );
    expect(noDiffLast.code).toBe(0);
    expect(noDiffLast.stdout.join("\n").includes("\x1b[48;2;")).toBe(false);

    const diffLast = await cf(
      argv`--plain --color always --no-diff --diff`,
      { stdin: DIFF },
    );
    expect(diffLast.code).toBe(0);
    expect(diffLast.stdout.join("\n").includes("\x1b[48;2;")).toBe(true);
  });

  it("exits 0 cleanly on EPIPE when a downstream pipe reader closes early", async () => {
    const { runCommand } = await import("../src/util/process.ts");
    const dir = makeTempDirSync();
    try {
      const file = join(dir, "many.ts");
      writeTextFileSync(
        file,
        Array.from({ length: 5000 }, (_, i) => `export const v${i} = ${i};`)
          .join("\n") + "\n",
      );
      const cliPath = join(import.meta.dirname, "..", "cli.ts");
      const res = await runCommand("sh", {
        args: [
          "-c",
          '"$1" "$2" --plain --color always "$3" | head -n 1',
          "sh",
          process.execPath,
          cliPath,
          file,
        ],
      });
      expect(res.code).toBe(0);
      expect(new TextDecoder().decode(res.stderr)).toBe("");
    } finally {
      removeSync(dir, { recursive: true });
    }
  });
});
