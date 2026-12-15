import {
  appendFileSync,
  chmodSync,
  cpSync,
  existsSync,
  mkdirSync,
  readdirSync,
  readlinkSync,
  statSync,
  symlinkSync,
  utimesSync,
} from "node:fs";
import { dirname, join } from "node:path";
import process from "node:process";
import { fileURLToPath } from "node:url";
import {
  afterEach,
  assert,
  assertEquals,
  assertNotEquals,
  beforeEach,
  describe,
  it,
  makeTempDirSync,
  removeSync,
  runCommand,
} from "./test-support.ts";

const ROOT = join(dirname(fileURLToPath(import.meta.url)), "..");

function stageIsolatedCheckout(temp: string): string {
  const copy = join(temp, "checkout");
  mkdirSync(copy);
  for (
    const entry of [
      "hixide",
      "cli.ts",
      "package.json",
      "package-lock.json",
      "tsconfig.json",
      "mise.toml",
      "src",
      "scripts",
    ]
  ) {
    cpSync(join(ROOT, entry), join(copy, entry), { recursive: true });
  }
  chmodSync(join(copy, "hixide"), 0o755);

  const copyModules = join(temp, "shared-modules");
  mkdirSync(copyModules);
  for (const pkg of readdirSync(join(ROOT, "node_modules"))) {
    if (pkg === ".package-lock.json" || pkg === ".hixide-lock-stamp") continue;
    symlinkSync(
      join(ROOT, "node_modules", pkg),
      join(copyModules, pkg),
    );
  }
  cpSync(
    join(ROOT, "node_modules", ".package-lock.json"),
    join(copyModules, ".package-lock.json"),
  );
  const fresh = new Date(
    statSync(join(copy, "package-lock.json")).mtimeMs + 5_000,
  );
  utimesSync(join(copyModules, ".package-lock.json"), fresh, fresh);
  symlinkSync(copyModules, join(copy, "node_modules"));
  return copy;
}

describe("hixide POSIX launcher", () => {
  let temp = "";

  beforeEach(() => {
    temp = makeTempDirSync({ prefix: "hixide-launcher-" });
  });

  afterEach(() => {
    removeSync(temp, { recursive: true });
  });

  it("resolves symlinks inside symlinked parent directories and populates the XDG compile cache", async () => {
    const copy = stageIsolatedCheckout(temp);
    const isolatedLauncher = join(copy, "hixide");

    const realBin = join(temp, "real", "nested", "bin");
    const realTargetDir = join(temp, "real", "target");
    const cacheRoot = join(temp, "xdg-cache");
    mkdirSync(realBin, { recursive: true });
    mkdirSync(realTargetDir, { recursive: true });

    // Symlink a parent directory so lexical `..` differs from physical `cd -P`.
    const linkedBin = join(temp, "linked-bin");
    symlinkSync(realBin, linkedBin);

    const hop1 = join(realTargetDir, "hixide-real-link");
    symlinkSync(isolatedLauncher, hop1);
    const hop2 = join(realBin, "hx");
    symlinkSync("../../target/hixide-real-link", hop2);

    const decoder = new TextDecoder();
    const res = await runCommand(join(linkedBin, "hx"), {
      args: ["--plain", "--color", "never", "--language", "typescript"],
      input: new TextEncoder().encode("export const answer = 42;\n"),
      env: {
        PATH: `${dirname(process.execPath)}:${process.env.PATH ?? ""}`,
        XDG_CACHE_HOME: cacheRoot,
        NODE_COMPILE_CACHE: "",
      },
    });
    assertEquals(res.code, 0);
    assertEquals(decoder.decode(res.stdout), "export const answer = 42;\n");

    const compileCacheDir = join(cacheRoot, "hixide", "compile-cache");
    assertEquals(existsSync(compileCacheDir), true);
    assert(readdirSync(compileCacheDir).length > 0);
  });

  it("propagates non-zero exit codes and stderr diagnostics through a symlinked launcher", async () => {
    const copy = stageIsolatedCheckout(temp);
    const link = join(temp, "hx");
    symlinkSync(join(copy, "hixide"), link);
    const bad = await runCommand(link, {
      args: ["--not-a-valid-option"],
      env: {
        PATH: `${dirname(process.execPath)}:${process.env.PATH ?? ""}`,
        NODE_COMPILE_CACHE: join(temp, "cache"),
      },
    });
    assertEquals(bad.success, false);
    assertEquals(bad.code, 1);
    assert(new TextDecoder().decode(bad.stderr).includes("--not-a-valid-option"));
  });

  it("builds versioned dist/current bundles and retains the previous version across source edits", async () => {
    const copy = stageIsolatedCheckout(temp);
    const copiedLauncher = join(copy, "hixide");
    const currentLink = join(copy, "dist", "current");
    const copiedBundle = join(currentLink, "cli.mjs");
    assertEquals(existsSync(copiedBundle), false);

    const first = await runCommand(copiedLauncher, {
      args: ["--help"],
      env: {
        PATH: `${dirname(process.execPath)}:${process.env.PATH ?? ""}`,
        NODE_COMPILE_CACHE: join(temp, "cache"),
      },
    });
    assertEquals(first.code, 0);
    assertEquals(existsSync(copiedBundle), true);
    const v1 = readlinkSync(currentLink);

    // Add an exported binding to cli.ts so the emitted bundle digest changes,
    // and verify v1 stays intact alongside v2 for live sessions.
    appendFileSync(join(copy, "cli.ts"), "\nexport const REBUILD_MARKER = 1;\n");
    const oldTime = new Date(statSync(join(copy, "cli.ts")).mtimeMs - 10_000);
    utimesSync(copiedBundle, oldTime, oldTime);

    const second = await runCommand(copiedLauncher, {
      args: ["--help"],
      env: {
        PATH: `${dirname(process.execPath)}:${process.env.PATH ?? ""}`,
        NODE_COMPILE_CACHE: join(temp, "cache"),
      },
    });
    assertEquals(second.code, 0);
    const v2 = readlinkSync(currentLink);
    assertNotEquals(v1, v2);
    assertEquals(existsSync(join(copy, "dist", v1, "cli.mjs")), true);
    assertEquals(existsSync(join(copy, "dist", v2, "cli.mjs")), true);

    // A comment-only edit keeps the same emitted JS digest (v2) while refreshing
    // `cli.mjs`'s timestamp so later runs do not rebuild repeatedly.
    appendFileSync(join(copy, "cli.ts"), "\n// comment-only-edit\n");
    const staleBeforeComment = new Date(
      statSync(join(copy, "cli.ts")).mtimeMs - 10_000,
    );
    utimesSync(copiedBundle, staleBeforeComment, staleBeforeComment);

    const third = await runCommand(copiedLauncher, {
      args: ["--help"],
      env: {
        PATH: `${dirname(process.execPath)}:${process.env.PATH ?? ""}`,
        NODE_COMPILE_CACHE: join(temp, "cache"),
      },
    });
    assertEquals(third.code, 0);
    assertEquals(readlinkSync(currentLink), v2);
    const refreshedMtime = statSync(copiedBundle).mtimeMs;
    assert(refreshedMtime >= statSync(join(copy, "cli.ts")).mtimeMs);
  });
});
