"""Tests for review_stage. They need git and an APFS temporary directory."""

import contextlib
import ctypes
import glob
import io
import json
import os
import re
import shutil
import stat
import struct
import subprocess
import tempfile
import unittest
from unittest import mock

_home = tempfile.mkdtemp()
_config = os.path.join(_home, "gitconfig")
open(_config, "w").close()
os.environ.update({
    "GIT_CONFIG_GLOBAL": _config, "GIT_CONFIG_NOSYSTEM": "1",
    "GIT_AUTHOR_NAME": "Test", "GIT_AUTHOR_EMAIL": "test@invalid",
    "GIT_COMMITTER_NAME": "Test", "GIT_COMMITTER_EMAIL": "test@invalid",
})

import review_stage  # noqa: E402

LINES = "".join(f"line {i}\n" for i in range(1, 41))
EMPTY = "objects/e6/9de29bb2d1d6434b8b29ae775ad8c2e48c5391"


def git(cwd, *args):
    return subprocess.run(["git", "-C", cwd, *args], check=True,
                          capture_output=True).stdout.decode()


def write(root, rel, content):
    path = os.path.join(root, rel)
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w") as f:
        f.write(content)


def read(root, rel, mode="r"):
    with open(os.path.join(root, rel), mode) as f:
        return f.read()


class AttrList(ctypes.Structure):
    _fields_ = [("bitmapcount", ctypes.c_ushort),
                ("reserved", ctypes.c_ushort)] + [
        (name, ctypes.c_uint32)
        for name in ("common", "volume", "dir", "file", "extended")]


def clone_id(path):
    """The APFS clone identity of a file, which clones share and which
    increases as files are written."""
    attrs = AttrList(5, 0, 0, 0, 0, 0, 0x100)  # ATTR_CMNEXT_CLONEID
    buf = ctypes.create_string_buffer(64)
    # FSOPT_NOFOLLOW | FSOPT_ATTR_CMN_EXTENDED
    if ctypes.CDLL(None).getattrlist(os.fsencode(path), ctypes.byref(attrs),
                                     buf, 64, 0x21) != 0:
        raise OSError(path)
    return struct.unpack_from("<IQ", buf.raw)[1]


def times(root):
    """Each file's modification and birth times and each directory's birth
    time, leaving out .git. (Cloning a directory sets its modification
    time to the time of cloning.)"""
    out = {}
    for top, dirs, files in os.walk(root):
        if ".git" in dirs:
            dirs.remove(".git")
        for name in dirs:
            path = os.path.join(top, name)
            out[os.path.relpath(path, root)] = (os.lstat(path).st_birthtime,)
        for name in files:
            path = os.path.join(top, name)
            s = os.lstat(path)
            out[os.path.relpath(path, root)] = (s.st_mtime, s.st_birthtime)
    return out


class Staging(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.repo = os.path.join(self.tmp.name, "repo")
        os.mkdir(self.repo)
        git(self.repo, "init", "-q", "-b", "main")
        write(self.repo, ".gitignore", "build/\n")
        write(self.repo, "a.txt", LINES)
        write(self.repo, "dir/b.txt", "b\n")
        write(self.repo, "gone.txt", "gone\n")
        write(self.repo, "c.txt", LINES)
        write(self.repo, "swap", "a file\n")
        git(self.repo, "add", "-A")
        git(self.repo, "commit", "-q", "-m", "base")
        write(self.repo, "build/output.txt", "built\n")
        write(self.repo, "cache/.gitignore", "*\n")
        write(self.repo, "cache/data.txt", "cached\n")
        os.makedirs(os.path.join(self.repo, "build", "nested", ".git"))
        write(self.repo, "build/nested/inner.txt", "inner\n")
        os.makedirs(os.path.join(self.repo, "other", ".git"))

    def tearDown(self):
        self.tmp.cleanup()

    def stage(self, out, *args, names=("🦜", "🦆"), printed=None):
        with contextlib.redirect_stdout(printed or io.StringIO()):
            return review_stage.stage(review_stage.parse(
                ["-C", self.repo, *args, os.path.join(self.tmp.name, out),
                 *names]))

    def change_worktree(self):
        write(self.repo, "a.txt", LINES.replace("line 3\n", "line three\n"))
        os.remove(os.path.join(self.repo, "gone.txt"))
        write(self.repo, "dir/new.txt", "new\n")
        os.remove(os.path.join(self.repo, "swap"))
        write(self.repo, "swap/inner.txt", "a directory\n")

    def test_reviewers_cannot_tell_which_version_came_first(self):
        self.change_worktree()
        git(self.repo, "update-index", "--assume-unchanged", "a.txt")
        state = (git(self.repo, "status", "--porcelain"),
                 git(self.repo, "rev-parse", "HEAD"),
                 read(self.repo, ".git/index", "rb"))
        out = os.path.join(self.tmp.name, "out")
        assignment = self.stage("out", "--base", "HEAD",
                                "--copy-ignored", "build")
        # Before anything reads the trees, every file in them has the
        # same access time.
        self.assertEqual(len({os.lstat(os.path.join(top, n)).st_atime_ns
                              for top, dirs, files in os.walk(out)
                              if ".git" not in top.split(os.sep)
                              for n in files if n not in (
                                  "README.md", "patch.diff",
                                  review_stage.MARKER)}), 1)
        self.assertEqual(sorted(assignment.values()), [False, True])
        self.assertEqual(sorted(os.listdir(out)),
                         sorted([*assignment, review_stage.MARKER]))
        self.assertEqual(state, (
            git(self.repo, "status", "--porcelain"),
            git(self.repo, "rev-parse", "HEAD"),
            read(self.repo, ".git/index", "rb")))

        seen = {}
        for name, forward in assignment.items():
            place = os.path.join(out, name)
            self.assertEqual(sorted(os.listdir(place)),
                             ["README.md", "after", "before", "patch.diff"])
            before, after = (os.path.join(place, "before"),
                             os.path.join(place, "after"))
            stamp = times(before)["a.txt"]
            self.assertEqual(stamp[0], stamp[1])
            for tree in (before, after):
                stat = git(tree, "ls-files", "--debug")
                self.assertEqual(
                    set(re.findall(r"(?:time|dev|ino|uid|gid): (\S+)", stat)),
                    {"0:0", "0"}, stat)
                # The index and the empty object, which `add -N` writes
                # for files to be added, are written for the reviewer.
                inside = {p: v for p, v in times(
                    os.path.join(tree, ".git")).items()
                    if p not in ("index", "objects/e6", EMPTY)}
                self.assertEqual({v[-1] for v in inside.values()},
                                 {stamp[1]}, inside)
                self.assertEqual({v[0] for v in inside.values() if len(v) > 1},
                                 {stamp[0]}, inside)
            new, old = (after, before) if forward else (before, after)
            self.assertEqual(read(old, "a.txt"), LINES)
            self.assertIn("line three\n", read(new, "a.txt"))
            self.assertTrue(os.path.exists(os.path.join(old, "gone.txt")))
            self.assertFalse(os.path.exists(os.path.join(new, "gone.txt")))
            self.assertFalse(os.path.exists(os.path.join(old, "dir/new.txt")))
            self.assertEqual(read(new, "dir/new.txt"), "new\n")
            for tree in (before, after):
                self.assertEqual(read(tree, "build/output.txt"), "built\n")
                self.assertFalse(os.path.exists(os.path.join(tree, "cache")))
                self.assertFalse(os.path.exists(os.path.join(tree, "other")))

            patch = read(place, "patch.diff")
            self.assertNotIn("diff --git b/", patch)
            self.assertIn("--- a/a.txt\n+++ b/a.txt\n", patch)
            self.assertIn(("-line 3\n+line three\n" if forward
                           else "-line three\n+line 3\n"), patch)
            self.assertEqual(git(after, "diff", "HEAD"), patch)
            self.assertIn("deleted file", patch)
            self.assertEqual(git(before, "status", "--porcelain"), "")

            for tree in (before, after):
                self.assertNotIn("Test", read(tree, ".git/logs/HEAD"))
                log = git(tree, "log", "--all", "--format=%an %ae %ad %cd %s")
                seen.setdefault("log", set()).add(log)
                self.assertEqual(len(log.splitlines()), 1)
                self.assertEqual(git(tree, "rev-parse", "HEAD^{tree}"),
                                 git(before, "rev-parse", "HEAD^{tree}"))
            seen.setdefault("readme", set()).add(read(place, "README.md"))
            pack = [line.split() for line in git(
                before, "verify-pack", "-v", *glob.glob(os.path.join(
                    before, ".git/objects/pack/*.idx"))).splitlines()
                if re.match(r"[0-9a-f]{40} ", line)]
            self.assertEqual([len(o) for o in pack], [5] * len(pack))
            self.assertEqual([o[0] for o in pack], sorted(o[0] for o in pack))

            a, b = times(before), times(after)
            for path in set(a) & set(b):
                # A file in one tree can be a directory in the other.
                kept = min(len(a[path]), len(b[path]))
                self.assertEqual(a[path][-kept:], b[path][-kept:], path)
            shared = [".gitignore", "c.txt", "dir/b.txt", "build/output.txt"]
            for path in shared:
                self.assertEqual(clone_id(os.path.join(before, path)),
                                 clone_id(os.path.join(after, path)), path)
            for tree, own in ((old, ["a.txt", "gone.txt"]),
                              (new, ["a.txt", "dir/new.txt"])):
                self.assertGreater(
                    min(clone_id(os.path.join(tree, p)) for p in own),
                    max(clone_id(os.path.join(tree, p)) for p in shared))
            for path in set(a) ^ set(b):
                self.assertEqual({**a, **b}[path], stamp, path)
            seen[forward] = (a, b)
        self.assertEqual(len(seen["log"]), 1)
        self.assertEqual(len(seen["readme"]), 1)
        self.assertEqual(seen[True], seen[False][::-1])

    def test_edits_made_as_the_index_was_written_count(self):
        # The index records a modification time long past for the file.
        # The edit keeps the file's size and that time, and the index is
        # given that time too, so only git's check for files changed as
        # the index was written finds the edit.
        git(self.repo, "config", "core.trustctime", "false")
        past = 10**18
        os.utime(os.path.join(self.repo, "dir/b.txt"), ns=(past, past))
        git(self.repo, "update-index", "--refresh")
        write(self.repo, "dir/b.txt", "B\n")
        for rel in ("dir/b.txt", ".git/index"):
            os.utime(os.path.join(self.repo, rel), ns=(past, past))
        assignment = self.stage("out", "--base", "HEAD")
        for name, forward in assignment.items():
            self.assertIn("-b\n+B\n" if forward else "-B\n+b\n",
                          read(os.path.join(self.tmp.name, "out", name),
                               "patch.diff"))

    def test_small_edits_to_added_files_have_precise_blind_ranges(self):
        original = "".join(f"new line {i}\n" for i in range(1, 1001))
        write(self.repo, "added.txt", original)
        write(self.repo, "unchanged.txt", original)
        self.stage("one", "--base", "HEAD")
        write(self.repo, "added.txt", original.replace(
            "new line 500\n", "corrected line\n"))
        assignment = self.stage("two", "--base", "HEAD", "--since-last")
        for name, forward in assignment.items():
            place = os.path.join(self.tmp.name, "two", name)
            self.assertEqual(read(os.path.join(self.tmp.name, "two", name),
                                  review_stage.CHANGES),
                             "added.txt: before line 500, after line 500\n")
            self.assertEqual(read(place, "before/added.txt"),
                             original if forward else read(self.repo, "added.txt"))
            self.assertEqual(read(place, "after/added.txt"),
                             read(self.repo, "added.txt") if forward else original)
            self.assertEqual(read(place, "before/unchanged.txt"), original)
            self.assertEqual(read(place, "after/unchanged.txt"), original)
        source = review_stage.Source(self.repo)
        recovery = read(self.repo, source.git_path("review-stage.patch"))
        self.assertIn("+new line 1\n", recovery)
        self.assertIn("+corrected line\n", recovery)

    def test_removed_lines_in_an_added_file_leave_a_precise_gap(self):
        write(self.repo, "added.txt", LINES)
        self.stage("one", "--base", "HEAD")
        write(self.repo, "added.txt", LINES.replace("line 20\n", ""))
        assignment = self.stage("two", "--base", "HEAD", "--since-last")
        for name, forward in assignment.items():
            self.assertEqual(read(os.path.join(self.tmp.name, "two", name),
                                  review_stage.CHANGES),
                             "added.txt: before line 20, after gap after line 19\n"
                             if forward else
                             "added.txt: before gap after line 19, after line 20\n")

    def test_reverted_changes_are_listed_without_a_current_patch_hunk(self):
        write(self.repo, "a.txt", LINES.replace("line 3\n", "changed\n"))
        write(self.repo, "dir/b.txt", "other change\n")
        self.stage("one", "--base", "HEAD")
        write(self.repo, "a.txt", LINES)
        assignment = self.stage("two", "--base", "HEAD", "--since-last")
        for name in assignment:
            self.assertEqual(read(os.path.join(self.tmp.name, "two", name),
                                  review_stage.CHANGES),
                             "a.txt: before line 3, after line 3\n")

    def test_a_complete_revert_is_reviewable(self):
        write(self.repo, "a.txt", LINES.replace("line 3\n", "changed\n"))
        self.stage("one", "--base", "HEAD")
        write(self.repo, "a.txt", LINES)
        assignment = self.stage("two", "--base", "HEAD", "--since-last")
        for name in assignment:
            self.assertEqual(read(os.path.join(self.tmp.name, "two", name),
                                  review_stage.CHANGES),
                             "a.txt: before line 3, after line 3\n")

    def test_relocated_identical_edits_are_both_listed(self):
        block = "one\ntwo\nthree\ntarget\nfive\nsix\nseven\n"
        original = block + "separator\n" + block
        write(self.repo, "repeated.txt", original)
        git(self.repo, "add", "repeated.txt")
        git(self.repo, "commit", "-q", "-m", "repeated")
        write(self.repo, "repeated.txt", original.replace("target\n", "fixed\n", 1))
        self.stage("one", "--base", "HEAD")
        write(self.repo, "repeated.txt", block + "separator\n" +
              block.replace("target\n", "fixed\n"))
        assignment = self.stage("two", "--base", "HEAD", "--since-last")
        for name in assignment:
            self.assertCountEqual(read(os.path.join(self.tmp.name, "two", name),
                                       review_stage.CHANGES).splitlines(), [
                "repeated.txt: before line 4, after line 4",
                "repeated.txt: before line 12, after line 12"])

    def test_each_orientation_uses_its_own_asymmetric_diff_locations(self):
        write(self.repo, "swap.txt", "A\nB\n")
        self.stage("one", "--base", "HEAD")
        write(self.repo, "swap.txt", "B\nA\n")
        assignment = self.stage("two", "--base", "HEAD", "--since-last")
        for name in assignment:
            place = os.path.join(self.tmp.name, "two", name)
            self.assertCountEqual(read(place, review_stage.CHANGES).splitlines(), [
                "swap.txt: before line 1, after gap before line 1",
                "swap.txt: before gap after line 2, after line 2"])
            patch = git(os.path.join(place, "after"), "diff", "-U0",
                        "--no-textconv", "HEAD", "--", "swap.txt")
            self.assertIn("@@ -1 +0,0 @@", patch)
            self.assertIn("@@ -2,0 +2 @@", patch)

    def test_insertions_do_not_reselect_shifted_or_unchanged_added_lines(self):
        write(self.repo, "a.txt", LINES.replace("line 30\n", "changed\n"))
        write(self.repo, "added.txt", LINES)
        self.stage("one", "--base", "HEAD")
        write(self.repo, "a.txt", "start\n" + read(self.repo, "a.txt"))
        write(self.repo, "added.txt", LINES.replace(
            "line 20\n", "inserted\nline 20\n").replace("line 30\n", "fixed\n"))
        assignment = self.stage("two", "--base", "HEAD", "--since-last")
        for name, forward in assignment.items():
            self.assertEqual(read(os.path.join(self.tmp.name, "two", name),
                                  review_stage.CHANGES), (
                "a.txt: before gap before line 1, after line 1\n"
                "added.txt: before gap after line 19, after line 20\n"
                "added.txt: before line 30, after line 31\n" if forward else
                "a.txt: before line 1, after gap before line 1\n"
                "added.txt: before line 20, after gap after line 19\n"
                "added.txt: before line 31, after line 30\n"))

    def test_followup_packets_use_the_previous_candidate_and_hide_orientation(self):
        source = review_stage.Source(self.repo)
        base = source.resolve("HEAD")
        write(self.repo, "a.txt", LINES.replace("line 3\n", "first\n"))
        git(self.repo, "commit", "-q", "-am", "first")
        middle = source.resolve("HEAD")
        write(self.repo, "a.txt", read(self.repo, "a.txt").replace(
            "line 30\n", "second\n"))
        git(self.repo, "commit", "-q", "-am", "second")
        head = source.resolve("HEAD")
        write(self.repo, "a.txt", read(self.repo, "a.txt").replace(
            "line 35\n", "third\n"))
        git(self.repo, "commit", "-q", "-am", "third")
        last = source.resolve("HEAD")
        for previous, current, locations in (
                ((base, head), (middle, head), []),
                ((base, head), (base, last), [35]),
                ((base, head), (middle, last), [35])):
            with self.subTest(locations=locations):
                listed = review_stage.changed_ranges(source.diff(
                    previous[1], current[1], "-U0"))
                expected = [f"a.txt: before line {n}, after line {n}"
                            for n in locations]
                self.assertEqual(listed, expected)
                self.assertEqual(review_stage.changed_ranges(
                    source.diff(current[1], previous[1], "-U0")),
                    expected)
        self.stage("one", "--base", "HEAD~3", "--head", "HEAD~1")
        assignment = self.stage("two", "--base", "HEAD~2", "--head", "HEAD",
                                "--since-last")
        for name, forward in assignment.items():
            place = os.path.join(self.tmp.name, "two", name)
            self.assertEqual(read(place, review_stage.CHANGES),
                             "a.txt: before line 35, after line 35\n")
            for side in ("before", "after"):
                lines = read(place, side + "/a.txt").splitlines()
                self.assertEqual(lines[2], "first")
                self.assertEqual(lines[29], "second")
                self.assertEqual(lines[34], "third" if (side == "after") == forward
                                 else "line 35")
                objects = git(os.path.join(place, side), "cat-file",
                              "--batch-all-objects", "--batch-check=%(objectname)")
                self.assertNotIn(base, objects.splitlines())
        recovery = read(self.repo, source.git_path("review-stage.patch"))
        self.assertNotIn("+first\n", recovery)
        for line in ("+second\n", "+third\n"):
            self.assertIn(line, recovery)

    def test_copy_to_move_corrections_select_the_removed_file(self):
        write(self.repo, "old.txt", LINES)
        git(self.repo, "add", "old.txt")
        git(self.repo, "commit", "-q", "-m", "old")
        write(self.repo, "new.txt", LINES.replace("line 20\n", "changed\n"))
        self.stage("one", "--base", "HEAD")
        os.remove(os.path.join(self.repo, "old.txt"))
        assignment = self.stage("two", "--base", "HEAD", "--since-last")
        for name, forward in assignment.items():
            self.assertEqual(read(os.path.join(self.tmp.name, "two", name),
                                  review_stage.CHANGES),
                             "old.txt: before lines 1-40, no after lines\n"
                             if forward else
                             "old.txt: no before lines, after lines 1-40\n")

    def test_nontext_changes_and_removed_files_are_listed(self):
        write(self.repo, "deleted.txt", "deleted\n" + LINES)
        write(self.repo, "executable.txt", "executable\n")
        write(self.repo, "renamed.txt", "renamed\n" + LINES)
        with open(os.path.join(self.repo, "binary"), "wb") as f:
            f.write(b"\0one")
        write(self.repo, "empty", "")
        with open(os.path.join(self.repo, "removed-binary"), "wb") as f:
            f.write(b"\0removed")
        self.stage("one", "--base", "HEAD")
        os.remove(os.path.join(self.repo, "deleted.txt"))
        os.remove(os.path.join(self.repo, "empty"))
        os.remove(os.path.join(self.repo, "removed-binary"))
        os.chmod(os.path.join(self.repo, "executable.txt"), 0o755)
        os.rename(os.path.join(self.repo, "renamed.txt"),
                  os.path.join(self.repo, "renamed-again.txt"))
        with open(os.path.join(self.repo, "binary"), "wb") as f:
            f.write(b"\0two")
        assignment = self.stage("two", "--base", "HEAD", "--since-last")
        for name in assignment:
            self.assertEqual(read(os.path.join(self.tmp.name, "two", name),
                                  review_stage.CHANGES),
                             "binary: the whole file\n"
                             "deleted.txt: before lines 1-41, no after lines\n"
                             "empty: the whole file\n"
                             "executable.txt: the whole file\n"
                             "removed-binary: the whole file\n"
                             "renamed-again.txt: the whole file\n"
                             if assignment[name] else
                             "binary: the whole file\n"
                             "deleted.txt: no before lines, after lines 1-41\n"
                             "empty: the whole file\n"
                             "executable.txt: the whole file\n"
                             "removed-binary: the whole file\n"
                             "renamed.txt: the whole file\n")

    def test_later_rounds_list_only_the_ranges_that_changed(self):
        write(self.repo, "a.txt", LINES.replace("line 3\n", "line three\n")
              .replace("line 30\n", "line thirty\n"))
        git(self.repo, "mv", "c.txt", "é c.txt")
        write(self.repo, "é c.txt", LINES.replace("line 5\n", "line five\n"))
        git(self.repo, "commit", "-q", "-am", "change")
        first = self.stage("one", "--base", "HEAD~1", "--head", "HEAD")
        write(self.repo, "a.txt", read(self.repo, "a.txt").replace(
            "line thirty\n", "line thirty\nline thirty-one\n"))
        write(self.repo, "é c.txt", read(self.repo, "é c.txt").replace(
            "line 35\n", "line thirty-five\n"))
        git(self.repo, "commit", "-q", "-am", "fix")
        assignment = self.stage("two", "--base", "HEAD~2", "--head", "HEAD",
                                "--since-last", names=("🦜", "🦆", "🐓"))
        self.assertEqual({n: assignment[n] for n in first}, first)
        for name, forward in assignment.items():
            place = os.path.join(self.tmp.name, "two", name)
            self.assertIn(review_stage.CHANGES, read(place, "README.md"))
            self.assertEqual(read(place, review_stage.CHANGES), (
                "a.txt: before gap after line 30, after line 31\n"
                "é c.txt: before line 35, after line 35\n" if forward
                else "a.txt: before line 31, after gap after line 30\n"
                "é c.txt: before line 35, after line 35\n"))
        assignment = self.stage("three", "--base", "HEAD~2", "--head",
                                "HEAD", "--since-last")
        for name in assignment:
            self.assertEqual(
                read(os.path.join(self.tmp.name, "three", name),
                     review_stage.CHANGES),
                "Nothing in the patch has changed.\n")
        self.assertNotIn(review_stage.CHANGES, os.listdir(
            os.path.join(self.tmp.name, "one", name)))

    def test_any_staging_can_be_the_one_compared_with(self):
        record = os.path.join(self.repo, git(
            self.repo, "rev-parse", "--git-path", "review-stage.json").strip())
        write(self.repo, "a.txt", LINES.replace("line 3\n", "line three\n"))
        git(self.repo, "commit", "-q", "-am", "change")
        self.stage("one", "--base", "HEAD~1")
        first = read(self.repo, record)
        write(self.repo, "a.txt", read(self.repo, "a.txt").replace(
            "line 30\n", "line thirty\n"))
        # The selected staging supplies the previous candidate,
        # independently of the recovery patch's base.
        printed = io.StringIO()
        self.stage("wrong", "--base", "HEAD", "--since-last",
                   names=("🐓", "🦢"), printed=printed)
        self.assertIn("Compared with " + os.path.join(
            os.path.realpath(self.tmp.name), "one") + " (staged ",
            printed.getvalue())
        self.assertIn("1 file changed, 1 insertion(+), 1 deletion(-)\n"
                      "  Changed regions since then: 1\n", printed.getvalue())

        def listed(out, *since):
            assignment = self.stage(out, "--base", "HEAD~1", *since,
                                    names=("🦉", "🦤"))
            forward = next(n for n, f in assignment.items() if f)
            return read(os.path.join(self.tmp.name, out, forward),
                        review_stage.CHANGES)
        self.assertEqual(listed("again", "--since-last"),
                         "Nothing in the patch has changed.\n")
        self.assertEqual(listed("right", "--since", os.path.join(
            self.tmp.name, "x", "..", "one")),
                         "a.txt: before line 30, after line 30\n")

        with self.assertRaisesRegex(review_stage.Failure,
                                    r"staged into:\n  \S+/one \(staged "
                                    r".*\n  \S+/wrong .*\n.*again.*\n.*right"):
            self.stage("missing", "--since", "elsewhere")
        self.assertFalse(os.path.exists(os.path.join(self.tmp.name,
                                                     "missing")))
        # A record with only one staging, whose directory it lacks.
        staging = json.loads(first)["stagings"][0]
        del staging["out"], staging["time"]
        write(self.repo, record, json.dumps(staging))
        self.assertEqual(listed("old", "--since-last"),
                         "a.txt: before line 30, after line 30\n")
        with self.assertRaisesRegex(
                review_stage.Failure,
                "staged into:\n  a staging whose directory was not recorded"
                "\n  .*/old "):
            self.stage("missing", "--since", "one")

    def test_each_step_is_reported_as_it_starts(self):
        def steps(out, first, *args):
            printed = io.StringIO()
            self.stage(out, *args, printed=printed)
            lines = printed.getvalue().splitlines()
            self.assertTrue(lines[-4].startswith("Staged "))
            self.assertEqual(lines[:-12], first + [
                "Copying the objects of both versions",
                "Writing the files both versions share",
                "Writing the files the versions do not share",
                "Checking the two versions' trees",
                "Setting the times of every file",
                "Comparing the two versions",
                "Making 🦜's directory", "Making 🦆's directory"])
            self.assertCountEqual([re.sub("[0-9a-f]{40}", "V", line)
                                   for line in lines[-12:-4]], [
                f"Removing {name}" for name in (
                    "objects.git", "shared", "V", "V", "V.git", "V.git",
                    "V.files", "V.files")])

        self.change_worktree()
        steps("worktree", ["Reading the working tree"], "--base", "HEAD")
        git(self.repo, "add", "-A")
        git(self.repo, "commit", "-q", "-m", "change")
        steps("commit", [], "--base", "HEAD~1", "--head", "HEAD")

    def test_the_base_is_where_the_head_branched_from_it(self):
        git(self.repo, "checkout", "-q", "-b", "topic")
        write(self.repo, "a.txt", LINES.replace("line 3\n", "line three\n"))
        git(self.repo, "commit", "-q", "-am", "change")
        git(self.repo, "checkout", "-q", "main")
        write(self.repo, "c.txt", "moved on\n")
        git(self.repo, "commit", "-q", "-am", "unrelated")
        git(self.repo, "checkout", "-q", "topic")
        git(self.repo, "branch", "-q", "--set-upstream-to", "main")
        write(self.repo, "dir/b.txt", "uncommitted\n")
        for out, args in (("default", []), ("named", ["--base", "main"]),
                          ("head", ["--base", "main", "--head", "HEAD"])):
            for name, forward in self.stage(out, *args).items():
                patch = read(os.path.join(self.tmp.name, out, name),
                             "patch.diff")
                self.assertIn("line three", patch)
                self.assertNotIn("c.txt", patch)
                self.assertEqual("dir/b.txt" in patch, out != "head")

    def test_a_change_of_attributes_rewrites_every_file(self):
        def stage(out, adds):
            for name, forward in self.stage(out, "--base", "HEAD").items():
                place = os.path.join(self.tmp.name, out, name)
                crlf, lf = (("after", "before") if forward == adds
                            else ("before", "after"))
                self.assertIn(b"line 1\r\n", read(place, crlf + "/a.txt",
                                                   "rb"))
                self.assertNotIn(b"\r", read(place, lf + "/a.txt", "rb"))

        write(self.repo, ".gitattributes", "*.txt text eol=crlf\n")
        stage("adds", True)
        git(self.repo, "add", "-A")
        git(self.repo, "commit", "-q", "-m", "attributes")
        os.remove(os.path.join(self.repo, ".gitattributes"))
        stage("removes", False)

    def test_files_are_written_with_the_repository_attributes(self):
        write(self.repo, ".gitattributes", "a.txt text eol=crlf\n")
        git(self.repo, "add", ".gitattributes")
        git(self.repo, "commit", "-q", "-m", "attributes")
        write(self.repo, ".git/info/attributes", "c.txt text eol=crlf\n")
        self.change_worktree()
        for name in self.stage("out", "--base", "HEAD"):
            place = os.path.join(self.tmp.name, "out", name)
            for tree in ("before", "after"):
                for path in ("a.txt", "c.txt"):
                    self.assertIn(b"line 1\r\n", read(os.path.join(
                        place, tree), path, "rb"))
            self.assertEqual(git(os.path.join(place, "before"), "status",
                                 "--porcelain"), "")
            self.assertEqual(git(os.path.join(place, "after"), "diff",
                                 "HEAD"), read(place, "patch.diff"))

    def test_unnormalized_files_and_textconv_do_not_get_in_the_way(self):
        with open(os.path.join(self.repo, "crlf.txt"), "wb") as f:
            f.write(b"one\r\ntwo\r\n")
        git(self.repo, "add", "crlf.txt")
        git(self.repo, "commit", "-q", "-m", "crlf")
        write(self.repo, ".gitattributes", "* text\n*.dat diff=upper\n")
        write(self.repo, "x.dat", "hello\n")
        git(self.repo, "add", ".gitattributes", "x.dat")
        git(self.repo, "commit", "-q", "-m", "attributes")
        git(self.repo, "config", "diff.upper.textconv", "tr a-z A-Z <")
        write(self.repo, "x.dat", "world\n")
        self.stage("out", "--base", "HEAD")
        backup = git(self.repo, "rev-parse", "--git-path",
                     "review-stage.patch").strip()
        git(self.repo, "apply", "--check", "-R",
            os.path.join(self.repo, backup))

    def test_links_are_kept_and_the_readme_compares_them(self):
        # Like a project whose directories for each agent mirror its
        # directory of skills with links, one of them to a skill that
        # does not exist.
        for skill in ("one", "two"):
            write(self.repo, f"skills/{skill}/SKILL.md", skill + "\n")
        for mirror in (".claude/skills", ".agents/skills"):
            os.makedirs(os.path.join(self.repo, mirror))
            for skill in ("one", "two", "missing"):
                os.symlink(f"../../skills/{skill}",
                           os.path.join(self.repo, mirror, skill))
        os.symlink("skills/one", os.path.join(self.repo, "latest"))
        os.symlink("skills/two", os.path.join(self.repo, "old"))
        git(self.repo, "add", "-A")
        git(self.repo, "commit", "-q", "-m", "links")

        def links(root):
            return {os.path.relpath(os.path.join(top, n), root):
                    os.readlink(os.path.join(top, n))
                    for top, dirs, files in os.walk(root)
                    if ".git" not in top.split(os.sep)
                    for n in dirs + files
                    if os.path.islink(os.path.join(top, n))}
        versions = [links(self.repo)]
        os.remove(os.path.join(self.repo, "latest"))
        os.symlink("skills/two", os.path.join(self.repo, "latest"))
        os.remove(os.path.join(self.repo, "old"))
        os.symlink("skills/one", os.path.join(self.repo, "new"))
        versions.append(links(self.repo))
        self.assertEqual(len(versions[0]), 8)

        for name, forward in self.stage("out", "--base", "HEAD").items():
            place = os.path.join(self.tmp.name, "out", name)
            old, new = ("before", "after") if forward else ("after", "before")
            self.assertEqual(links(os.path.join(place, old)), versions[0])
            self.assertEqual(links(os.path.join(place, new)), versions[1])
            command = re.search(r"^    (diff .*)$", read(place, "README.md"),
                                re.M).group(1).split()
            result = subprocess.run(command, cwd=place, capture_output=True,
                                    text=True)
            self.assertEqual(result.stderr, "")
            self.assertEqual(result.stdout, (
                "Symbolic links before/latest and after/latest differ\n"
                f"Only in {new}: new\n"
                f"Only in {old}: old\n"))
            # Following the links instead fails on these trees.
            self.assertNotEqual(subprocess.run(
                [a for a in command if a != "--no-dereference"], cwd=place,
                capture_output=True, text=True).stderr, "")

    def test_the_tree_check_finds_wrong_and_stray_files(self):
        index = os.path.join(self.tmp.name, "index")
        with open(index, "wb") as f:
            f.write(read(self.repo, ".git/index", "rb"))
        env = review_stage.at(os.path.join(self.repo, ".git"), self.repo,
                              index)
        tree = {line.split(b"\t", 1)[1]: line for line in review_stage.split(
            subprocess.run(["git", "-C", self.repo, "ls-tree", "-r", "-z",
                            "HEAD"], check=True,
                           capture_output=True).stdout)}
        review_stage.check(self.repo, env, tree, ["build", "cache"])
        with self.assertRaisesRegex(review_stage.Failure,
                                    "stray cache/.gitignore"):
            review_stage.check(self.repo, env, tree,
                               ["build", "cache/data.txt"])
        write(self.repo, "stray.txt", "stray\n")
        with self.assertRaisesRegex(review_stage.Failure, "stray stray.txt"):
            review_stage.check(self.repo, env, tree, ["build", "cache"])
        os.remove(os.path.join(self.repo, "stray.txt"))
        os.chmod(os.path.join(self.repo, "a.txt"), 0o755)
        with self.assertRaisesRegex(review_stage.Failure,
                                    "a.txt as 100755, not 100644"):
            review_stage.check(self.repo, env, tree, ["build", "cache"])
        os.remove(os.path.join(self.repo, "a.txt"))
        with self.assertRaisesRegex(review_stage.Failure, "lacks a.txt"):
            review_stage.check(self.repo, env, tree, ["build", "cache"])
        os.mkdir(os.path.join(self.repo, "a.txt"))
        with self.assertRaisesRegex(review_stage.Failure,
                                    "a.txt as something else"):
            review_stage.check(self.repo, env, tree, ["build", "cache"])
        os.rmdir(os.path.join(self.repo, "a.txt"))
        write(self.repo, "a.txt", LINES)
        os.rename(os.path.join(self.repo, "dir"),
                  os.path.join(self.repo, "moved"))
        write(self.repo, "dir", "a file\n")
        with self.assertRaisesRegex(review_stage.Failure, "lacks dir/b.txt"):
            review_stage.check(self.repo, env, tree, ["build", "cache",
                                                      "moved"])

    def test_mistakes_fail_without_leaving_anything_behind(self):
        cases = [
            ("out", ["--base", "HEAD"], "nothing to review"),
            ("out", ["--base", "HEAD", "--since-last"],
             "nothing has been staged"),
            ("out", [], "--base"),
            ("repo/out", ["--base", "HEAD"], "inside the worktree"),
            ("missing/out", ["--base", "HEAD"], "cannot create"),
            ("out", ["--copy-ignored", "a.txt"], "does not ignore"),
            ("out", ["--copy-ignored", "nothing"], "no such"),
            ("out", ["--copy-ignored", "../x"], "not inside"),
            ("out", ["--base=-x"], "not a revision"),
            ("out", ["--base", "HEAD", "--head=-x"], "not a revision"),
            ("out", ["--base", "HEAD", "--since", ""],
             "nothing has been staged"),
            ("out", ["--base", git(self.repo, "commit-tree", "-m", "x",
                                   "HEAD^{tree}").strip()],
             "and HEAD share no history"),
        ]
        for out, args, message in cases:
            with self.assertRaisesRegex(review_stage.Failure, message):
                self.stage(out, *args)
            self.assertFalse(os.path.exists(os.path.join(self.tmp.name, out)))
        record = os.path.join(self.repo, git(
            self.repo, "rev-parse", "--git-path", "review-stage.json").strip())
        good = '{"base": "x", "head": "y", "forward": {}'
        for content in ("[]", "{", '{"stagings": [1]}', '{"stagings": {}}',
                        '{"base": "x"}', '{"base": 1, "head": "y",'
                        ' "forward": {}}', good + ', "forward": "x"}',
                        good + ', "out": "z"}', good + ', "time": 1.5}'):
            write(self.repo, record, content)
            with self.assertRaisesRegex(review_stage.Failure, "cannot read"):
                self.stage("out", "--base", "HEAD")
        os.remove(record)
        with self.assertRaisesRegex(review_stage.Failure, "distinct"):
            self.stage("out", "--base", "HEAD", names=("🦜", "🦜"))
        self.change_worktree()
        self.stage("out", "--base", "HEAD")
        with self.assertRaisesRegex(review_stage.Failure, "cannot create"):
            self.stage("out", "--base", "HEAD")
        head = git(self.repo, "rev-parse", "HEAD").strip()
        git(self.repo, "update-index", "--add", "--cacheinfo",
            f"160000,{head},sub")
        git(self.repo, "commit", "-q", "-m", "submodule")
        with self.assertRaisesRegex(review_stage.Failure, "submodules"):
            self.stage("sub", "--base", "HEAD~1", "--head", "HEAD")
        self.assertFalse(os.path.exists(os.path.join(self.tmp.name, "sub")))

    def remove(self, out, deno):
        printed, errors = io.StringIO(), io.StringIO()
        with mock.patch.dict(os.environ, {"DENO_DIR": deno}), \
                contextlib.redirect_stdout(printed), \
                contextlib.redirect_stderr(errors):
            rc = review_stage.main(["--remove", out])
        return rc, printed.getvalue(), errors.getvalue()

    def test_removal_deletes_the_staging_and_only_its_cached_code(self):
        self.change_worktree()
        self.stage("out", "--base", "HEAD")
        # The temporary directory is under /var, a symbolic link to
        # /private/var, and Deno names each module by the path it was given.
        out = os.path.join(self.tmp.name, "out")
        real = os.path.realpath(out)
        self.assertIn(out, review_stage.spellings(real))
        self.assertIn("/tmp", review_stage.spellings("/private/tmp"))
        self.assertEqual(review_stage.spellings("/private/tmpx"),
                         ["/private/tmpx"])
        deno = os.path.join(self.tmp.name, "deno")
        locked = os.path.join(out, "🦆/after/modules/pkg")
        write(locked, "x.go", "package x\n")
        os.chmod(locked, 0)
        os.chmod(os.path.dirname(locked), 0o555)
        # Links to a directory outside OUT are removed, and what they link
        # to is left as it is.
        outside = os.path.join(self.tmp.name, "outside")
        write(outside, "x.txt", "outside\n")
        os.chmod(outside, 0o555)
        for link in ("link", "🦆/after/link"):
            os.symlink(outside, os.path.join(out, link))
        # A file that cannot be deleted stops the removal, which can be run
        # again once it can be.
        stuck = os.path.join(out, "🦜/after/stuck.txt")
        write("/", stuck, "stuck\n")
        os.chflags(stuck, stat.UF_IMMUTABLE)
        os.chmod(out, 0o555)
        rc, printed, errors = self.remove(out, deno)
        first = printed.splitlines()
        self.assertEqual(rc, 1)
        self.assertEqual(first[-1], "Removing 🦜")
        self.assertRegex(errors, r"^review-stage: \[Errno 1\] Operation not"
                         r" permitted: .*\nRun --remove again once that is"
                         r" fixed\.\n$")
        self.assertTrue(os.path.isfile(os.path.join(out, review_stage.MARKER)))
        os.chflags(stuck, 0)
        cache = os.path.join(deno, "gen", "file")
        compiled = [cache + root + "/🦜/after/mod.ts.js"
                    for root in (out, real)]
        kept = [cache + real + "2/mod.ts.js",
                cache + os.path.dirname(real) + "/mod.ts.js",
                cache + self.repo + "/mod.ts.js"]
        for path in compiled + kept:
            write("/", path, "compiled\n")
        rc, printed, errors = self.remove(out, deno)
        self.assertEqual((rc, errors), (0, ""))
        lines = printed.splitlines()
        self.assertEqual(lines[:2] + lines[-1:], [
            f"Removed {cache + real}", f"Removed {cache + out}",
            f"Removed {real}"])
        # Each reviewer's directory is reported once as its deletion
        # starts, and the one that could not be deleted again.
        self.assertCountEqual(first[:-1] + lines[2:-1], [
            "Removing 🦜", "Removing 🦆"])
        for path in [out, cache + out, cache + real]:
            self.assertFalse(os.path.lexists(path), path)
        for path in kept:
            self.assertEqual(read("/", path), "compiled\n")
        self.assertEqual(stat.S_IMODE(os.stat(outside).st_mode), 0o555)
        self.assertEqual(read(outside, "x.txt"), "outside\n")
        printed = io.StringIO()
        self.stage("again", "--base", "HEAD", "--since", out, printed=printed)
        self.assertIn(f"Compared with {real} (staged ", printed.getvalue())

        # Nothing review-stage did not make is touched, including a staging
        # that is already gone.
        for path in (out, self.repo, os.path.dirname(self.repo)):
            write("/", cache + path + "/mod.ts.js", "compiled\n")
            rc, printed, errors = self.remove(path, deno)
            self.assertEqual((rc, printed), (1, ""))
            self.assertIn("not a directory that review-stage made", errors)
            self.assertEqual(read("/", cache + path + "/mod.ts.js"),
                             "compiled\n")
        self.assertEqual(read(self.repo, "a.txt").count("line"), 40)

    @unittest.skipUnless(shutil.which("deno"), "needs Deno")
    def test_deno_caches_code_where_removal_looks_for_it(self):
        deno = os.path.join(self.tmp.name, "deno")
        write(self.tmp.name, "🦜/mod.ts", "export const x: number = 1;\n")
        paths = review_stage.spellings(os.path.realpath(self.tmp.name))
        self.assertIn(self.tmp.name, paths)
        with mock.patch.dict(os.environ, {"DENO_DIR": deno,
                                          "DENO_NO_UPDATE_CHECK": "1"}):
            for root in paths:
                subprocess.run(["deno", "run", "--no-config",
                                os.path.join(root, "🦜/mod.ts")],
                               check=True, capture_output=True)
                self.assertTrue(os.path.isfile(
                    review_stage.deno_cache() + root + "/🦜/mod.ts.js"))

    def test_the_deno_cache_is_where_deno_puts_it(self):
        t = self.tmp.name
        for env, root in (
                ({"DENO_DIR": t + "/d", "XDG_CACHE_HOME": t + "/x"}, t + "/d"),
                ({"DENO_DIR": os.path.relpath(t + "/d"),
                  "XDG_CACHE_HOME": t + "/x"}, t + "/d"),
                ({"DENO_DIR": "", "XDG_CACHE_HOME": t + "/x"}, t + "/x/deno"),
                ({"DENO_DIR": "", "XDG_CACHE_HOME": ""},
                 t + "/Library/Caches/deno")):
            with mock.patch.dict(os.environ, {**env, "HOME": t}):
                self.assertEqual(review_stage.deno_cache(), root + "/gen/file")
                if shutil.which("deno"):
                    info = subprocess.run(["deno", "info", "--json"],
                                          check=True, capture_output=True)
                    self.assertEqual(os.path.normpath(
                        json.loads(info.stdout)["denoDir"]), root)

    def test_removal_takes_only_the_directory(self):
        for argv in (["--remove", "out", "🦜"], ["--remove", "--base", "HEAD",
                                                "out"], ["out"]):
            with self.assertRaises(SystemExit), \
                    contextlib.redirect_stderr(io.StringIO()):
                review_stage.parse(argv)
        self.assertTrue(review_stage.parse(["--remove", "out"]).remove)


class Locations(unittest.TestCase):
    def test_text_and_binary_file_locations(self):
        patch = (b"diff --git a/x b/x\nindex 1..2 100644\n--- a/x\n+++ b/x\n"
                 b"@@ -0,0 +1 @@\n+one\n"
                 b"@@ -5,2 +6,0 @@ context\n-a\n-b\n"
                 b"diff --git a/y b/y\nindex 3..4 100644\n"
                 b"Binary files a/y and b/y differ\n")
        self.assertEqual(list(review_stage.file_changes(patch)), [
            (("x", "x"), [((0, 0), (0, 1)), ((4, 6), (6, 6))]),
            (("y", "y"), None)])
        quoted = (b'diff --git "a/\\tab" "b/\\tab"\nindex 5..6 100644\n'
                  b'Binary files "a/\\tab" and "b/\\tab" differ\n')
        self.assertEqual(list(review_stage.file_changes(quoted)),
                         [(("\tab", "\tab"), None)])


if __name__ == "__main__":
    unittest.main()
