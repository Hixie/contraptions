import { assert, makeTempDir, remove, runCommand, writeTextFile } from "./test-support.ts";
import { chmod } from "node:fs/promises";
import process from "node:process";

export const SHOW = [
  "commit 0123456789abcdef0123456789abcdef01234567",
  "Author: A B <a@b.example>",
  "Date:   Wed Jul 1 12:00:00 2026 -0700",
  "",
  "    Subject line",
  "    ",
  "    Body paragraph.",
  "",
  "diff --git a/f b/f",
  "@@ -1 +1 @@",
  "-old",
  "+new",
].join("\n").split("\n");

export async function git(
  root: string,
  args: string[],
  stdin?: string,
  env?: Record<string, string>,
): Promise<string> {
  const o = await runCommand("git", {
    args,
    cwd: root,
    env,
    input: stdin !== undefined ? new TextEncoder().encode(stdin) : undefined,
    stdout: "piped",
    stderr: "piped",
  });
  return new TextDecoder().decode(o.stdout);
}

export async function installHook(
  root: string,
  name: string,
  script: string,
) {
  const path = `${root}/.git/hooks/${name}`;
  await writeTextFile(path, `#!/bin/sh\n${script}\n`);
  await chmod(path, 0o755);
}

export function shellQuote(value: string): string {
  return `'${value.replaceAll("'", `'\\''`)}'`;
}

export async function initReftable(root: string): Promise<boolean> {
  const initialized = await runCommand("git", {
    args: ["init", "-q", "--ref-format=reftable"],
    cwd: root,
    stdout: "null",
    stderr: "null",
  });
  return initialized.success;
}

/** Whether this machine's Git can create a repository with reftable ref
 * storage. */
export async function supportsReftable(): Promise<boolean> {
  const root = await makeTempDir();
  try {
    return await initReftable(root);
  } finally {
    await remove(root, { recursive: true });
  }
}

export async function withGitShim<T>(
  body: string,
  callback: () => T | Promise<T>,
): Promise<T> {
  const lookup = await runCommand("which", {
    args: ["git"],
    stdout: "piped",
    stderr: "piped",
  });
  assert(lookup.success, "the real Git executable is available");
  const realGitPath = new TextDecoder().decode(lookup.stdout).trim();
  const shimDir = await makeTempDir();
  const shim = `${shimDir}/git`;
  await writeTextFile(
    shim,
    `#!/bin/sh
${body}
exec ${shellQuote(realGitPath)} "$@"
`,
  );
  await chmod(shim, 0o755);
  const originalPath = process.env.PATH;
  process.env.PATH = `${shimDir}:${originalPath ?? ""}`;
  try {
    return await callback();
  } finally {
    if (originalPath === undefined) delete process.env.PATH;
    else process.env.PATH = originalPath;
    await remove(shimDir, { recursive: true });
  }
}

/** Initialize a repository at `root` on branch `main` whose one commit holds
 * `f.txt`. Returns false when Git cannot create the requested ref storage. */
export async function initRepository(
  root: string,
  storage: "files" | "reftable" = "files",
): Promise<boolean> {
  if (storage === "reftable") {
    if (!await initReftable(root)) return false;
  } else {
    await git(root, ["init", "-q"]);
  }
  await git(root, ["symbolic-ref", "HEAD", "refs/heads/main"]);
  await git(root, ["config", "user.email", "t@t.test"]);
  await git(root, ["config", "user.name", "Test"]);
  await writeTextFile(`${root}/f.txt`, "one\ntwo\nthree\n");
  await git(root, ["add", "f.txt"]);
  await git(root, ["commit", "-q", "-m", "original"]);
  return true;
}

/** The object id `name` resolves to in the repository at `root`. */
export async function revParse(root: string, name: string): Promise<string> {
  return (await git(root, ["rev-parse", name])).trim();
}

/** A new commit on top of HEAD that no ref names. */
export async function unreferencedCommit(root: string): Promise<string> {
  return (await git(root, [
    "commit-tree",
    "HEAD^{tree}",
    "-p",
    "HEAD",
    "-m",
    "other",
  ])).trim();
}
