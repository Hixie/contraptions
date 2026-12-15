/**
 * Bundles `cli.ts` and the worker entry modules into a content-hashed
 * subdirectory of `dist/` as ECMAScript modules, then atomically replaces the
 * `dist/current` symbolic link. `typescript`, `web-tree-sitter`, and the
 * grammar packages remain external imports loaded on demand.
 */

import { createHash } from "node:crypto";
import {
  existsSync,
  mkdirSync,
  mkdtempSync,
  readdirSync,
  readFileSync,
  renameSync,
  rmSync,
  statSync,
  symlinkSync,
  utimesSync,
} from "node:fs";
import { dirname, join } from "node:path";
import process from "node:process";
import { fileURLToPath } from "node:url";
import { build } from "esbuild";

const KEPT_VERSIONS = 8;

const root = join(dirname(fileURLToPath(import.meta.url)), "..");
const outDir = join(root, "dist");
mkdirSync(outDir, { recursive: true });
const startedAt = new Date();
const staging = mkdtempSync(join(outDir, ".staging-"));

try {
  await build({
    absWorkingDir: root,
    entryPoints: [
      "cli.ts",
      "src/parseworker.ts",
      "src/languages/typescript/programworker.ts",
    ],
    bundle: true,
    splitting: true,
    format: "esm",
    platform: "node",
    target: "node24",
    external: [
      "typescript",
      "web-tree-sitter",
      "tree-sitter-*",
      "@tree-sitter-grammars/*",
      "@binclusive/*",
    ],
    outdir: staging,
    entryNames: "[name]",
    outExtension: { ".js": ".mjs" },
    logLevel: "silent",
  });

  const hash = createHash("sha256");
  for (const name of readdirSync(staging).sort()) {
    hash.update(name);
    hash.update("\0");
    hash.update(readFileSync(join(staging, name)));
    hash.update("\0");
  }
  const versionName = `v-${hash.digest("hex").slice(0, 16)}`;
  const versionDir = join(outDir, versionName);
  const currentLink = join(outDir, "current");

  if (!existsSync(join(versionDir, "cli.mjs"))) {
    try {
      renameSync(staging, versionDir);
    } catch (error) {
      if (!existsSync(join(versionDir, "cli.mjs"))) throw error;
    }
  }

  // Set entry modification times to `startedAt` even when `versionDir` already
  // exists. `dist/current/cli.mjs` then stays newer than every input read
  // during this build.
  for (const entry of ["cli.mjs", "parseworker.mjs", "programworker.mjs"]) {
    utimesSync(join(versionDir, entry), startedAt, startedAt);
  }

  const tmpLink = join(
    outDir,
    `.current-${process.pid}-${crypto.randomUUID()}`,
  );
  symlinkSync(versionName, tmpLink);
  renameSync(tmpLink, currentLink);

  const versions = readdirSync(outDir)
    .filter((entry) => entry.startsWith("v-") && entry !== versionName)
    .map((entry) => {
      let mtime = 0;
      try {
        mtime = statSync(join(outDir, entry, "cli.mjs")).mtimeMs;
      } catch {
        mtime = 0;
      }
      return { entry, mtime };
    })
    .sort((a, b) => b.mtime - a.mtime);

  for (const { entry } of versions.slice(KEPT_VERSIONS - 1)) {
    rmSync(join(outDir, entry), { recursive: true, force: true });
  }
} finally {
  rmSync(staging, { recursive: true, force: true });
}
