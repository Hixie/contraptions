import process from "node:process";
import { mkdir, stat } from "node:fs/promises";
import { isErrorCode } from "../src/util/process.ts";
import { assert, assertEquals, assertThrows, makeTempDir, remove, test, writeTextFile } from "./test-support.ts";
import { describeFailure } from "../src/util/describe-failure.ts";

import {
  commitSubjects,
  findCommitMessages,
  realGit,
} from "../src/commitmsg.ts";
import {
  git,
  initReftable,
  installHook,
  shellQuote,
} from "./view-commitmsg-test-helpers.ts";

test("findCommitMessages: a Merge header line is skipped", () => {
  const lines = [
    "commit abcdef1234567",
    "Merge: 111 222",
    "Author: A B <a@b>",
    "Date:   today",
    "",
    "    Merge branch 'x'",
    "",
  ];
  const msgs = findCommitMessages(lines);
  assertEquals(msgs.length, 1);
  assertEquals(msgs[0].start, 5);
  assertEquals(msgs[0].end, 5);
});

test("commitSubjects: a commit with no discernible subject is absent", () => {
  const lines = ["commit deadbeef", "Author: A", "", "diff --git a/f b/f"];
  assertEquals(commitSubjects(lines).has("deadbeef"), false);
});

test({
  name: "realGit: preserves an explicitly empty core.hooksPath",
  ignore: process.platform === "win32",
  async fn() {
    const root = await makeTempDir();
    try {
      await git(root, ["init", "-q"]);
      await git(root, ["config", "user.email", "t@t.test"]);
      await git(root, ["config", "user.name", "Test"]);
      await git(root, ["commit", "-q", "--allow-empty", "-m", "original"]);
      const marker = `${root}/post-commit-ran`;
      await installHook(
        root,
        "post-commit",
        `printf ran > ${shellQuote(marker)}`,
      );
      await git(root, ["config", "core.hooksPath", ""]);
      const runner = realGit(root);
      const original = runner.headSha();
      assert(original, "repository has a HEAD commit");

      runner.amendCommit("amended", new Map(), original);

      let hookRan = true;
      try {
        await stat(marker);
      } catch (error) {
        if (isErrorCode(error, "ENOENT")) hookRan = false;
        else throw error;
      }
      assert(!hookRan, "the disabled hook did not run");
    } finally {
      await remove(root, { recursive: true });
    }
  },
});

test("realGit: amends reftable commits in a linked worktree", async () => {
  const parent = await makeTempDir();
  const root = `${parent}/repository`;
  const linked = `${parent}/linked`;
  try {
    await mkdir(root);
    if (!await initReftable(root)) return;
    await git(root, ["config", "user.email", "t@t.test"]);
    await git(root, ["config", "user.name", "Test"]);
    await writeTextFile(`${root}/f.txt`, "original\n");
    await git(root, ["add", "f.txt"]);
    await git(root, ["commit", "-q", "-m", "original"]);
    await git(root, ["worktree", "add", "-q", "-b", "topic", linked]);
    const runner = realGit(linked);
    const original = runner.headSha();
    const branch = runner.headRef!();
    assert(original && branch, "the linked worktree has a branch and commit");

    const result = runner.amendCommit(
      "linked amend",
      new Map([[`${linked}/f.txt`, "linked\n"]]),
      original,
      branch,
    );

    assert(result.head !== original, "the linked-worktree commit was replaced");
    assertEquals(runner.headSha(), result.head);
    assertEquals(await git(linked, ["show", "HEAD:f.txt"]), "linked\n");
    assertEquals((await git(root, ["rev-parse", branch])).trim(), result.head);
  } finally {
    await remove(parent, { recursive: true });
  }
});

test("realGit: amends selected files and preserves unrelated staged changes", async () => {
  const root = await makeTempDir();
  try {
    await git(root, ["init", "-q"]);
    await git(root, ["config", "user.email", "t@t.test"]);
    await git(root, ["config", "user.name", "Test"]);
    await writeTextFile(`${root}/selected.txt`, "old selected\n");
    await writeTextFile(`${root}/unrelated.txt`, "old unrelated\n");
    await git(root, ["add", "selected.txt", "unrelated.txt"]);
    await git(root, ["commit", "-q", "-m", "original"]);

    await writeTextFile(`${root}/selected.txt`, "new selected\n");
    await writeTextFile(`${root}/unrelated.txt`, "staged unrelated\n");
    await git(root, ["add", "unrelated.txt"]);

    const runner = realGit(root);
    const head = runner.headSha();
    assert(head, "repository has a HEAD commit");
    const status = runner.amendCommit(
      "amended",
      new Map([[`${root}/selected.txt`, "new selected\n"]]),
      head,
    );
    assert(status.status.includes("Amended"), status.status);
    assertEquals(
      await git(root, ["show", "HEAD:selected.txt"]),
      "new selected\n",
    );
    assertEquals(
      await git(root, ["show", "HEAD:unrelated.txt"]),
      "old unrelated\n",
    );
    assertEquals(
      await git(root, ["show", ":unrelated.txt"]),
      "staged unrelated\n",
    );
  } finally {
    await remove(root, { recursive: true });
  }
});

test("realGit: preserves assume-unchanged and skip-worktree index flags", async () => {
  const root = await makeTempDir();
  try {
    await git(root, ["init", "-q"]);
    await git(root, ["config", "user.email", "t@t.test"]);
    await git(root, ["config", "user.name", "Test"]);
    await writeTextFile(`${root}/assume.txt`, "old assume\n");
    await writeTextFile(`${root}/skip.txt`, "old skip\n");
    await git(root, ["add", "assume.txt", "skip.txt"]);
    await git(root, ["commit", "-q", "-m", "original"]);
    await git(root, ["update-index", "--assume-unchanged", "assume.txt"]);
    await git(root, ["update-index", "--skip-worktree", "skip.txt"]);
    const runner = realGit(root);
    const head = runner.headSha();
    assert(head, "repository has a HEAD commit");

    runner.amendCommit(
      "amended",
      new Map([
        [`${root}/assume.txt`, "pager assume\n"],
        [`${root}/skip.txt`, "pager skip\n"],
      ]),
      head,
    );
    assert(
      (await git(root, ["ls-files", "-v", "assume.txt"])).startsWith("h "),
    );
    assert((await git(root, ["ls-files", "-t", "skip.txt"])).startsWith("S "));
  } finally {
    await remove(root, { recursive: true });
  }
});

test({
  name: "realGit: reflog ownership distinguishes a hook's replacement commit",
  ignore: process.platform === "win32",
  async fn() {
    const root = await makeTempDir();
    try {
      await git(root, ["init", "-q"]);
      await git(root, ["config", "user.email", "t@t.test"]);
      await git(root, ["config", "user.name", "Test"]);
      await writeTextFile(`${root}/f.txt`, "base\n");
      await git(root, ["add", "f.txt"]);
      await git(root, ["commit", "-q", "-m", "base"]);
      await writeTextFile(`${root}/f.txt`, "original\n");
      await git(root, ["commit", "-qam", "original"]);
      await git(root, ["branch", "topic"]);

      const runner = realGit(root);
      const branch = runner.headRef!();
      const head = runner.headSha();
      assert(branch && head, "repository has a branch and HEAD commit");
      const parent = (await git(root, ["rev-parse", `${head}^`])).trim();
      const tree = (await git(root, ["rev-parse", `${head}^{tree}`])).trim();
      const authorName = (await git(root, [
        "show",
        "-s",
        "--format=%an",
        head,
      ])).trim();
      const authorEmail = (await git(root, [
        "show",
        "-s",
        "--format=%ae",
        head,
      ])).trim();
      const authorDate = (await git(root, [
        "show",
        "-s",
        "--format=%aI",
        head,
      ])).trim();
      const replacement = (await git(
        root,
        ["commit-tree", tree, "-p", parent],
        "amended\n",
        {
          GIT_AUTHOR_NAME: authorName,
          GIT_AUTHOR_EMAIL: authorEmail,
          GIT_AUTHOR_DATE: authorDate,
          GIT_COMMITTER_DATE: "2001-01-01T00:00:00+00:00",
        },
      )).trim();
      assert(replacement !== head, "the hook replacement is a new commit");
      await installHook(
        root,
        "post-commit",
        `git update-ref refs/heads/topic ${shellQuote(replacement)} ${
          shellQuote(head)
        }\ngit checkout -q topic`,
      );

      let error = "";
      try {
        runner.amendCommit("amended", new Map(), head, branch);
      } catch (caught) {
        error = describeFailure(caught);
      }
      assert(error.length > 0, "the branch-switching amend failed");
      assertEquals(await git(root, ["rev-parse", branch]), `${head}\n`);
      assertEquals(
        await git(root, ["rev-parse", "refs/heads/topic"]),
        `${replacement}\n`,
      );
    } finally {
      await remove(root, { recursive: true });
    }
  },
});

test("realGit: rejects both multi-stage and lone unmerged index entries", async () => {
  const root = await makeTempDir();
  try {
    await git(root, ["init", "-q"]);
    await git(root, ["config", "user.email", "t@t.test"]);
    await git(root, ["config", "user.name", "Test"]);
    const path = `${root}/selected.txt`;
    await writeTextFile(path, "original\n");
    await git(root, ["add", "selected.txt"]);
    await git(root, ["commit", "-q", "-m", "original"]);
    const object = (await git(root, ["rev-parse", "HEAD:selected.txt"])).trim();
    const runner = realGit(root);
    const head = runner.headSha();
    assert(head && object, "repository has a committed file");

    await git(root, ["update-index", "--force-remove", "selected.txt"]);
    await git(
      root,
      ["update-index", "--index-info"],
      `100644 ${object} 1\tselected.txt\n100644 ${object} 2\tselected.txt\n`,
    );
    assertThrows(
      () =>
        runner.amendCommit(
          "amended",
          new Map([[path, "pager\n"]]),
          head,
        ),
      Error,
      "unmerged entries",
    );

    await git(root, ["update-index", "--force-remove", "selected.txt"]);
    await git(
      root,
      ["update-index", "--index-info"],
      `100644 ${object} 1\tselected.txt\n`,
    );
    assertThrows(
      () =>
        runner.amendCommit(
          "amended",
          new Map([[path, "pager\n"]]),
          head,
        ),
      Error,
      "unmerged entry",
    );
    assertEquals(runner.headSha(), head);
  } finally {
    await remove(root, { recursive: true });
  }
});

test({
  name:
    "realGit: follows a marked journal chain when rolling back nested commits",
  ignore: process.platform === "win32",
  async fn() {
    const root = await makeTempDir();
    try {
      await git(root, ["init", "-q"]);
      await git(root, ["config", "user.email", "t@t.test"]);
      await git(root, ["config", "user.name", "Test"]);
      await git(root, ["commit", "-q", "--allow-empty", "-m", "original"]);
      const runner = realGit(root);
      const branch = runner.headRef!();
      const head = runner.headSha();
      assert(branch && head, "repository has a branch and HEAD commit");
      const marker = `${root}/nested-hook-ran`;
      await installHook(
        root,
        "post-commit",
        `if test ! -e ${shellQuote(marker)}; then
  : > ${shellQuote(marker)}
  amended=$(git rev-parse HEAD)
  git commit --allow-empty -q -m nested
  printf '%s %s %s\n' ${shellQuote(head)} "$amended" ${
          shellQuote(branch)
        } > "$(dirname "$GIT_INDEX_FILE")/reference-transactions"
fi`,
      );

      const error = assertThrows(
        () => runner.amendCommit("amended", new Map(), head),
        Error,
        "HEAD changed during the amend",
      );
      assert(!error.message.includes("rollback failed"), error.message);
      assertEquals(runner.headSha(), head);
    } finally {
      await remove(root, { recursive: true });
    }
  },
});
