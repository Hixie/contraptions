#!/usr/bin/env python3
"""Stage a change in a git worktree for reviewers who must not be able to
tell which version came first. See README.md."""

import argparse
import ast
import ctypes
import errno
import functools
import json
import os
import random
import re
import shutil
import stat
import subprocess
import sys
import time

IDENTITY = {
    "GIT_AUTHOR_NAME": "review-stage",
    "GIT_AUTHOR_EMAIL": "review-stage@invalid",
    "GIT_AUTHOR_DATE": "@0 +0000",
    "GIT_COMMITTER_NAME": "review-stage",
    "GIT_COMMITTER_EMAIL": "review-stage@invalid",
    "GIT_COMMITTER_DATE": "@0 +0000",
}
DIFF = ["-c", "core.quotePath=false", "diff", "--no-color", "--no-ext-diff",
        "--no-relative", "-M", "--src-prefix=a/", "--dst-prefix=b/"]
CHANGES = "changed-since-previous-round.txt"
MARKER = ".review-stage"


class Failure(Exception):
    pass


def progress(message):
    """Print a line about the work at once."""
    print(message, flush=True)


_libc = ctypes.CDLL(None, use_errno=True)
_random = random.SystemRandom()


@functools.lru_cache(maxsize=None)
def environment():
    """The environment for git, without the variables that would point it
    at some other repository."""
    env = dict(os.environ)
    for name in subprocess.run(["git", "rev-parse", "--local-env-vars"],
                               capture_output=True, text=True,
                               check=True).stdout.split():
        env.pop(name, None)
    return env


def clone(src, dst):
    """Copy a file or a whole directory tree with clonefile(2), so that the
    copy shares its data blocks with the original and keeps its times."""
    if _libc.clonefile(os.fsencode(src), os.fsencode(dst), 1) != 0:
        err = ctypes.get_errno()
        hint = " (both must be on the same APFS volume)" if err in (
            errno.EXDEV, errno.ENOTSUP) else ""
        raise Failure(f"cannot clone {src} to {dst}: {os.strerror(err)}"
                      + hint)


def git(*args, input=None, env=None):
    result = subprocess.run(["git", *args], input=input,
                            capture_output=True,
                            env={**environment(), **(env or {})})
    if result.returncode != 0:
        raise Failure(f"git {' '.join(args)}: "
                      + (result.stderr + result.stdout).decode(
                          errors="replace").strip())
    return result.stdout


def text(*args, **kwargs):
    return os.fsdecode(git(*args, **kwargs)).strip()


def split(output):
    return [p for p in output.split(b"\0") if p]


def at(git_dir, work_tree, index=None):
    """The environment for running git on one git directory and tree."""
    env = {"GIT_DIR": git_dir, "GIT_WORK_TREE": work_tree}
    if index:
        env["GIT_INDEX_FILE"] = index
    return env


class Source:
    """The worktree holding the change."""

    def __init__(self, path):
        self.path = text("-C", path, "rev-parse", "--show-toplevel")
        self.git_dir = self.text("rev-parse", "--absolute-git-dir")

    def git(self, *args, **kwargs):
        return git("-C", self.path, *args, **kwargs)

    def text(self, *args, **kwargs):
        return text("-C", self.path, *args, **kwargs)

    def resolve(self, rev, kind="tree"):
        if rev.startswith("-"):
            raise Failure(f"{rev} is not a revision")
        return self.text("rev-parse", "--verify", f"{rev}^{{{kind}}}")

    def git_path(self, name):
        return os.path.join(self.path, self.text("rev-parse", "--git-path",
                                                 name))

    def worktree_tree(self, scratch):
        """The tree of the working tree as it is: tracked files with their
        current contents plus untracked files that are not ignored, leaving
        out nested repositories. The real index is not touched."""
        index = os.path.join(scratch, "worktree-index")
        # The copy keeps the index's modification time, which git compares
        # with each file's to find files changed as the index was written.
        if os.path.exists(self.git_path("index")):
            shutil.copy2(self.git_path("index"), index)
        env = {"GIT_INDEX_FILE": index}
        assumed = [line[2:] for line in split(self.git(
            "ls-files", "-z", "-v", env=env)) if line[:1].islower()]
        if assumed:
            self.git("update-index", "--no-assume-unchanged", "-z", "--stdin",
                     input=b"\0".join(assumed), env=env)
        self.git("add", "-u", env=env)
        untracked = [p for p in split(self.git(
            "ls-files", "-z", "-o", "--exclude-standard"))
            if not p.endswith(b"/")]
        if untracked:
            self.git("--literal-pathspecs", "add",
                     "--pathspec-from-file=-", "--pathspec-file-nul",
                     input=b"\0".join(untracked), env=env)
        return self.text("write-tree", env=env)

    def ignores(self, rel):
        return subprocess.run(
            ["git", "-C", self.path, "check-ignore", "-q", "--", rel],
            env=environment()).returncode == 0

    def diff(self, before, after, *extra):
        return self.git(*DIFF, *extra, before, after)


def stamp(root, paths, when):
    """Give each path that exists, and every directory above it, the same
    modification and birth times. (Setting a modification time earlier
    than a file's birth time on APFS sets the birth time to it too.)"""
    owned = {root}
    for rel in paths:
        while rel:
            owned.add(os.path.join(root, rel))
            rel = os.path.dirname(rel)
    for path in owned:
        if os.path.lexists(path):
            os.utime(path, (when, when), follow_symlinks=False)


def copy_new(src, dst):
    """Copy a file or symbolic link into newly allocated storage, in place
    of any file there already."""
    os.makedirs(os.path.dirname(dst), exist_ok=True)
    if os.path.lexists(dst):
        os.remove(dst)
    if os.path.islink(src):
        os.symlink(os.readlink(src), dst)
        return
    with open(src, "rb") as f, open(dst, "xb") as g:
        shutil.copyfileobj(f, g)
    os.chmod(dst, os.stat(src).st_mode & 0o777)


def build_masters(source, base, head, copied, scratch):
    """Write one tree and one git directory for each version, from which
    each reviewer's trees are cloned.

    The two trees are built the same way, so that nothing about their
    files says which version was written first. The files the versions
    share, and the copied ignored paths, are written once and cloned into
    both trees, so those files have the same storage and clone identity
    in both. Each version's other files are then written into newly
    allocated storage, in one random order across both trees.
    If the change touches a .gitattributes file, which decides how files
    are written out, no files count as shared. Every path that is not
    shared then gets the same times in both trees, and so does everything
    in both git directories. Both git directories hold the objects of
    both versions, so they differ only in their one commit."""
    changes = source.git("diff-tree", "-r", "-z", "--no-renames",
                         "--name-status", base, head).split(b"\0")[:-1]
    changes = list(zip(changes[::2], changes[1::2]))
    entries = {}
    for version in (base, head):
        entries[version] = {}
        for line in split(source.git("ls-tree", "-r", "-z", "--full-tree",
                                     version)):
            entries[version][line.split(b"\t", 1)[1]] = line
            if line.split(b" ", 2)[1] == b"commit":
                raise Failure("cannot stage submodules, such as "
                              + os.fsdecode(line.split(b"\t", 1)[1]))
    shared = set(entries[base].items()) & set(entries[head].items())
    if any(os.path.basename(p) == b".gitattributes" for _, p in changes):
        shared = set()
    own = {v: [line for p, line in entries[v].items()
               if (p, line) not in shared] for v in (base, head)}
    when = int(time.time())
    # Every step made once for each version takes the versions in this
    # order, so that the order in which things were written says nothing.
    order = list(dict.fromkeys((base, head)))
    _random.shuffle(order)
    trees = {v: os.path.join(scratch, v) for v in (base, head)}
    dirs = {v: os.path.join(scratch, v + ".git") for v in (base, head)}

    progress("Copying the objects of both versions")
    objects = os.path.join(scratch, "objects.git")
    git("init", "-q", "--bare", "--initial-branch=before", objects)
    git("-C", objects, "config", "core.bare", "false")
    # Objects in hash order, and with no deltas, so that neither the order
    # of the pack nor which object is stored as a change to which says
    # which version came first.
    listed = source.git("rev-list", "--objects", base, head).splitlines()
    git("-C", objects, "index-pack", "--stdin", input=source.git(
        "pack-objects", "-q", "--stdout", "--no-reuse-delta", "--window=0",
        input=b"".join(sorted(line.split(b" ", 1)[0] + b"\n"
                              for line in listed))))
    # The source repository's own settings for which files to ignore and
    # how to write them out, so that git in the trees sees what it would.
    for name in ("info/exclude", "info/attributes"):
        if os.path.exists(source.git_path(name)):
            shutil.copyfile(source.git_path(name),
                            os.path.join(objects, name))
    items = split(source.git("config", "-z", "--list", "--show-scope"))
    for scope, item in zip(items[::2], items[1::2]):
        key, _, value = item.partition(b"\n")
        if scope in (b"local", b"worktree") and re.fullmatch(
                rb"core\.(autocrlf|eol)|(filter|diff)\..+", key):
            git("-C", objects, "config", "--add", os.fsdecode(key),
                os.fsdecode(value))
    for version in order:
        clone(objects, dirs[version])
        commit = text("-C", dirs[version], "commit-tree", "--no-gpg-sign",
                      "-m", "The version in before/", version, env=IDENTITY)
        git("-C", dirs[version], "update-ref", "refs/heads/before", commit,
            env=IDENTITY)

    progress("Writing the files both versions share")
    common = os.path.join(scratch, "shared")
    os.mkdir(common)
    for rel in copied:
        os.makedirs(os.path.dirname(os.path.join(common, rel)), exist_ok=True)
        clone(os.path.join(source.path, rel), os.path.join(common, rel))
    shared_index = os.path.join(scratch, "shared.index")
    env = at(source.git_dir, common, shared_index)
    git("update-index", "-z", "--index-info",
        input=b"".join(line + b"\0" for _, line in shared), env=env)
    git("checkout-index", "-a", "-f", "-u", env=env)

    # Each version's other files are checked out with its whole index, so
    # that its .gitattributes files apply to them.
    index = {v: os.path.join(scratch, v + ".index") for v in (base, head)}
    names = {v: [line.split(b"\t", 1)[1] for line in own[v]]
             for v in (base, head)}
    progress("Writing the files the versions do not share")
    writes = []
    for version in order:
        clone(common, trees[version])
        shutil.copyfile(shared_index, index[version])
        files = os.path.join(scratch, version + ".files")
        os.mkdir(files)
        env = at(source.git_dir, files, index[version])
        git("update-index", "-z", "--index-info",
            input=b"".join(line + b"\0" for line in own[version]), env=env)
        git("checkout-index", "-f", "-z", "--stdin",
            input=b"".join(p + b"\0" for p in names[version]), env=env)
        writes += [(files, trees[version], os.fsdecode(p))
                   for p in names[version]]
    _random.shuffle(writes)
    for files, tree, rel in writes:
        copy_new(os.path.join(files, rel), os.path.join(tree, rel))

    progress("Checking the two versions' trees")
    for version in order:
        stamp(trees[version], [os.fsdecode(p) for v in (base, head)
                               for p in names[v]], when)
        check(trees[version], at(source.git_dir, trees[version],
                                 index[version]), entries[version], copied)
    progress("Setting the times of every file")
    for git_dir in dirs.values():
        stamp(git_dir, [os.path.relpath(os.path.join(top, name), git_dir)
                        for top, subdirs, files in os.walk(git_dir)
                        for name in subdirs + files], when)
    later = time.time_ns()
    for root in list(trees.values()) + list(dirs.values()):
        settle(root, later)
    return trees, dirs, changes


def settle(root, later):
    """Give every path under root the same access time, later than any
    modification time, so that no access time depends on when a file
    was written or read during the staging."""
    for top, subdirs, files in os.walk(root):
        for path in [top] + [os.path.join(top, n) for n in subdirs + files]:
            os.utime(path, ns=(later, os.lstat(path).st_mtime_ns),
                     follow_symlinks=False)


def check(tree, env, entries, copied):
    """Fail unless tree holds exactly the version's paths, each a file, an
    executable file or a symbolic link as the version records, and the
    copied ignored paths."""
    for rel, line in entries.items():
        rel, mode = os.fsdecode(rel), line.split(b" ", 1)[0].decode()
        try:
            st = os.lstat(os.path.join(tree, rel))
        except OSError:
            raise Failure(f"staged tree {tree} lacks {rel}")
        kind = ("120000" if stat.S_ISLNK(st.st_mode)
                else "something else" if not stat.S_ISREG(st.st_mode)
                else "100755" if st.st_mode & stat.S_IXUSR else "100644")
        if kind != mode:
            raise Failure(f"staged tree {tree} has {rel} as {kind}, not"
                          f" {mode}")
    for entry in split(git("ls-files", "-z", "-o", env=env)):
        entry = os.fsdecode(entry).rstrip("/")
        if not any(entry == c or entry.startswith(c + "/") for c in copied):
            raise Failure(f"staged tree {tree} has a stray {entry}")


def build_tree(master, git_dir, dst, added):
    """Clone a master tree and git directory into dst, and give it a new
    index holding the commit, with the files only dst has as intent to
    add, so that `git diff` shows the whole change. The index has no
    record of any file's times or inode, so it holds nothing from the
    staging; git fills those in the first time it runs there."""
    clone(master, dst)
    clone(git_dir, os.path.join(dst, ".git"))
    git("-C", dst, "read-tree", "HEAD")
    if added:
        git("-C", dst, "--literal-pathspecs", "add", "-N", "-f",
            "--pathspec-from-file=-", "--pathspec-file-nul",
            input=b"\0".join(added))


HUNK = re.compile(rb"^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@")


def file_changes(patch):
    """Yield each file's two names and zero-based, half-open hunk ranges.
    Missing text hunks denote a binary or metadata-only change."""
    for section in re.split(rb"(?m)^(?=diff --git )", patch):
        if not section:
            continue
        head, *parts = re.split(rb"(?m)^(?=@@ )", section)
        ranges = []
        for part in parts:
            values = HUNK.match(part).groups()
            pair = []
            for start, count in (values[:2], values[2:]):
                start, count = int(start), 1 if count is None else int(count)
                start -= bool(count)
                pair.append((start, start + count))
            ranges.append(tuple(pair))
        yield file_names(head.splitlines(keepends=True)), ranges or None


QUOTED = re.compile(rb'"(?:[^"\\]|\\.)*"')


def unquote(name):
    """Undo the quoting git applies to unusual file names."""
    if not QUOTED.fullmatch(name):
        return name
    return ast.literal_eval("b" + "".join(
        chr(c) if c < 128 else f"\\x{c:02x}" for c in name))


def file_names(lines):
    """The file's name in each tree, with None for an absent file."""
    names = {}
    for line in lines:
        for prefix in (b"+++ ", b"--- ", b"rename from ", b"rename to "):
            if line.startswith(prefix):
                names[prefix] = unquote(
                    line[len(prefix):].rstrip(b"\n").rstrip(b"\t"))
    if b"--- " in names and b"+++ " in names:
        return tuple(None if names[p] == b"/dev/null"
                     else os.fsdecode(names[p][2:])
                     for p in (b"--- ", b"+++ "))
    if b"rename from " in names and b"rename to " in names:
        return tuple(os.fsdecode(names[p]) for p in
                     (b"rename from ", b"rename to "))
    pair = lines[0][len(b"diff --git "):].rstrip(b"\n")
    quoted = QUOTED.match(pair)
    if quoted:
        name = os.fsdecode(unquote(quoted.group())[2:])
    else:
        half = len(pair) // 2
        if pair[half:half + 3] != b" b/" or pair[2:half] != pair[half + 3:]:
            raise Failure("cannot read file names from " + os.fsdecode(lines[0]))
        name = os.fsdecode(pair[2:half])
    return (None if any(line.startswith(b"new file mode ") for line in lines)
            else name,
            None if any(line.startswith(b"deleted file mode ") for line in lines)
            else name)


def changed_ranges(patch):
    """Describe the exact locations in an oriented patch."""

    def describe(side, name, span):
        if name is None:
            return f"no {side} lines"
        start, end = span
        if start == end:
            return (f"{side} gap after line {start}" if start
                    else f"{side} gap before line 1")
        if end == start + 1:
            return f"{side} line {end}"
        return f"{side} lines {start + 1}-{end}"

    listed = []
    for names, ranges in file_changes(patch):
        name = names[1] or names[0]
        if ranges is None:
            listed.append(name + ": the whole file")
        else:
            for spans in ranges:
                listed.append(name + ": " + ", ".join(
                    describe(label, n, span) for label, n, span in
                    zip(("before", "after"), names, spans)))
    return sorted(listed)


def well_formed(staging):
    """Whether a staging read from the record has the fields stage() wrote,
    or those of a record that predates the directory and time fields."""
    return (type(staging) is dict and type(staging.get("base")) is str
            and type(staging.get("head")) is str
            and type(staging.get("forward")) is dict
            and type(staging.get("out", "")) is str
            and type(staging.get("time", 0)) is int
            and ("out" in staging) == ("time" in staging))


def label(staging):
    """Where and when a recorded staging was made."""
    if "out" not in staging:
        return "a staging whose directory was not recorded"
    when = time.strftime("%Y-%m-%d %H:%M", time.localtime(staging["time"]))
    return f"{staging['out']} (staged {when})"


def readme(changes):
    body = """\
# Review materials

- `before/` is a complete copy of the project before the change.
- `after/` is a complete copy of the project after the change.
- `patch.diff` is the change, from `before/` to `after/`.
"""
    if changes:
        body += f"""\
- `{CHANGES}` lists the regions affected since the previous
  round of review, with locations in both trees. This packet compares
  two candidate versions in anonymous order. A gap marks the location
  of removed lines. Read this list first, then select source ranges or
  patch excerpts. The complete
  patch is available as context.
"""
    body += """
Each tree has its own git repository whose history is one commit
holding the contents of `before/`. In `after/` the change is not
committed, so `git status` and `git diff HEAD` there show it. You may
edit, build and run tests in either tree. Nothing you do here affects
anyone else, so there is no need to copy the trees or apply the patch.

To compare the trees file by file, run:

    diff -r --no-dereference -x .git before after

Without `--no-dereference`, `diff` follows symbolic links. It then
reports errors for links to missing files and for directories it
reaches twice, reports differences that are not there, and can miss a
change to where a link points.

Work only inside this directory. Other copies of the project, including
the directory you started in, are not the versions under review.
"""
    return body


def stage(args):
    source = Source(args.C)
    out = os.path.realpath(args.out)
    if out == source.path or out.startswith(source.path + os.sep):
        raise Failure(f"{out} is inside the worktree being staged")
    if len(set(args.names)) != len(args.names) or any(
            not n or "/" in n or n.startswith(".") for n in args.names):
        raise Failure("reviewer names must be distinct, must not start with"
                      " '.', and must not contain '/'")
    copied = [os.path.normpath(p) for p in args.copy_ignored]
    for rel in copied:
        if os.path.isabs(rel) or rel.split(os.sep)[0] == "..":
            raise Failure(f"--copy-ignored {rel}: not inside the worktree")
        if not os.path.lexists(os.path.join(source.path, rel)):
            raise Failure(f"--copy-ignored {rel}: no such file or directory")
        if not source.ignores(rel):
            raise Failure(f"--copy-ignored {rel}: git does not ignore it")
    record = source.git_path("review-stage.json")
    try:
        with open(record) as f:
            data = json.load(f)
        stagings = data.get("stagings", [data])
        if type(stagings) is not list or not all(map(well_formed, stagings)):
            raise ValueError("a staging is malformed")
    except FileNotFoundError:
        stagings = []
    except (ValueError, AttributeError) as e:
        raise Failure(f"cannot read {record}: {e!r}")
    previous = None
    if args.since_last or args.since is not None:
        if not stagings:
            raise Failure("nothing has been staged from this worktree yet")
        wanted = args.since is not None and os.path.realpath(args.since)
        matches = [s for s in stagings if not wanted or s.get("out") == wanted]
        if not matches:
            raise Failure(f"--since: nothing from this worktree was staged"
                          f" into {wanted}. It has staged into:"
                          + "".join(f"\n  {label(s)}" for s in stagings))
        previous = matches[-1]
        for tree in (previous["base"], previous["head"]):
            source.git("cat-file", "-e", tree + "^{tree}")
    if args.base:
        upstream = source.resolve(args.base, "commit")
    else:
        try:
            upstream = source.resolve("@{upstream}", "commit")
        except Failure as e:
            raise Failure(f"{e}\nName the version before the change with"
                          " --base.")
    after = source.resolve(args.head or "HEAD", "commit")
    try:
        base = source.resolve(source.text("merge-base", upstream, after))
    except Failure:
        raise Failure(f"{args.base or '@{upstream}'} and"
                      f" {args.head or 'HEAD'} share no history")
    recovery_base = base
    if previous:
        base = previous["head"]
    try:
        os.mkdir(out)
    except OSError as e:
        raise Failure(f"cannot create {out}: {e.strerror}")
    try:
        open(os.path.join(out, MARKER), "x").close()
        scratch = os.path.join(out, ".staging")
        os.mkdir(scratch)
        if args.head:
            head = source.resolve(args.head)
        else:
            progress("Reading the working tree")
            head = source.worktree_tree(scratch)
        if base == head and not previous:
            raise Failure("the base and the head are the same, so there is"
                          " nothing to review")
        trees, dirs, changes = build_masters(source, base, head, copied,
                                             scratch)
        only = {v: [p for s, p in changes if s == status]
                for v, status in ((head, b"A"), (base, b"D"))}
        kept = (previous or {}).get("forward", {})
        fresh = [n for n in args.names if n not in kept]
        made = [True, False] * (len(fresh) // 2)
        if len(fresh) % 2:
            made.append(_random.random() < 0.5)
        _random.shuffle(made)
        assignment = {n: kept[n] if n in kept else made.pop()
                      for n in args.names}
        progress("Comparing the two versions")
        versions = {True: (base, head), False: (head, base)}
        patches = {f: source.diff(*pair) for f, pair in versions.items()}
        if previous:
            listed = {f: changed_ranges(source.diff(*pair, "-U0", "--no-textconv"))
                      for f, pair in versions.items()}
        for name, forward in assignment.items():
            before, after = versions[forward]
            place = os.path.join(out, name)
            progress(f"Making {name}'s directory")
            os.mkdir(place)
            build_tree(trees[before], dirs[before],
                       os.path.join(place, "before"), [])
            build_tree(trees[after], dirs[before],
                       os.path.join(place, "after"), only[after])
            with open(os.path.join(place, "patch.diff"), "wb") as f:
                f.write(patches[forward])
            if previous:
                with open(os.path.join(place, CHANGES), "w") as f:
                    f.write("".join(c + "\n" for c in listed[forward])
                            if listed[forward]
                            else "Nothing in the patch has changed.\n")
            with open(os.path.join(place, "README.md"), "w") as f:
                f.write(readme(previous is not None))
        empty(scratch)
        os.rmdir(scratch)
    except BaseException:
        shutil.rmtree(out, ignore_errors=True)
        raise
    stagings.append({"out": out, "time": int(time.time()), "base": base,
                     "head": head, "forward": assignment})
    with open(f"{record}.{os.getpid()}", "w") as f:
        json.dump({"stagings": stagings}, f)
    os.replace(f.name, record)
    backup = source.git_path("review-stage.patch")
    with open(backup, "wb") as f:
        f.write(source.diff(recovery_base, head, "--binary", "--full-index",
                            "--no-textconv"))
    print(f"Staged {base[:12]}..{head[:12]}: "
          + source.text("diff", "--shortstat", base, head))
    for name, forward in assignment.items():
        print(f"  {os.path.join(out, name)}: "
              + ("the change as made" if forward else "the change reversed"))
    if previous:
        print(f"Compared with {label(previous)}: " + source.text(
            "diff", "--shortstat", previous["base"], previous["head"]))
        print(f"  Changed regions since then: {len(listed[True])}")
    print(f"Patch of the change as made: {backup}")
    return assignment


def empty(directory, keep=()):
    """Delete everything in directory but the names in keep, reporting each
    directory as its deletion starts."""
    with os.scandir(directory) as entries:
        for entry in entries:
            if entry.is_dir(follow_symlinks=False):
                progress(f"Removing {entry.name}")
                shutil.rmtree(entry.path)
            elif entry.name not in keep:
                os.remove(entry.path)


def spellings(path):
    """path, and each path that names it through a symbolic link at the top
    of the file system, such as /tmp for /private/tmp."""
    names = [path]
    with os.scandir("/") as entries:
        for entry in entries:
            if entry.is_symlink():
                real = os.path.realpath(entry.path)
                if (path + os.sep).startswith(real + os.sep):
                    names.append(entry.path + path[len(real):])
    return names


def deno_cache():
    """Where Deno keeps the compiled code of local modules: the directory
    under which a module at the absolute path P has its file at P plus
    '.js'."""
    root = (os.environ.get("DENO_DIR") or os.path.join(
        os.environ.get("XDG_CACHE_HOME")
        or os.path.expanduser("~/Library/Caches"), "deno"))
    return os.path.join(os.path.abspath(root), "gen", "file")


def remove(out):
    """Delete a directory that stage() made, after deleting what Deno
    cached elsewhere for the code in it under each name it can be
    reached by."""
    out = os.path.realpath(out)
    if not os.path.isfile(os.path.join(out, MARKER)):
        raise Failure(f"{out} has no {MARKER} file, so it is not a directory"
                      " that review-stage made")
    cache = deno_cache()
    try:
        for name in spellings(out):
            mirror = cache + name
            if os.path.lexists(mirror):
                shutil.rmtree(mirror)
                progress(f"Removed {mirror}")
        # Some tools, such as Go's module cache, make their directories
        # read only.
        def unlock(path):
            os.chmod(path, stat.S_IMODE(os.lstat(path).st_mode)
                     | stat.S_IRWXU, follow_symlinks=False)
        unlock(out)
        for top, subdirs, _ in os.walk(out):
            for name in subdirs:
                unlock(os.path.join(top, name))
        # The marker goes last, so that a removal that fails can be run
        # again.
        empty(out, keep={MARKER})
        os.remove(os.path.join(out, MARKER))
        os.rmdir(out)
    except OSError as e:
        raise Failure(f"{e}\nRun --remove again once that is fixed.")
    print(f"Removed {out}")


def parse(argv):
    parser = argparse.ArgumentParser(
        description="Stage a change for reviewers who must not be able to"
        " tell which version came first.")
    parser.add_argument("out", help="the directory to create (or, with"
                        " --remove, to delete)")
    parser.add_argument("names", nargs="*", default=[],
                        help="one name per reviewer")
    parser.add_argument("--remove", action="store_true",
                        help="in place of staging, delete OUT, which this"
                        " command must have made, and the compiled code that"
                        " Deno cached for the files in it")
    parser.add_argument("-C", default=".", metavar="WORKTREE",
                        help="the worktree holding the change")
    parser.add_argument("--base", help="the change starts at the merge base"
                        " of this commit and the head (default: the upstream"
                        " of HEAD)")
    parser.add_argument("--head", help="the version after the change"
                        " (default: the working tree, untracked files"
                        " included)")
    parser.add_argument("--copy-ignored", action="append", default=[],
                        metavar="PATH", help="an ignored file or directory,"
                        " relative to the top of the worktree, to copy into"
                        " both trees as it is (repeatable)")
    since = parser.add_mutually_exclusive_group()
    since.add_argument("--since-last", action="store_true",
                       help="list affected current-tree regions since"
                       " the last staging from this worktree")
    since.add_argument("--since", metavar="PREVIOUS",
                       help="list affected current-tree regions since"
                       " the last staging from this worktree into the"
                       " directory PREVIOUS")
    args = parser.parse_args(argv)
    if args.remove and any(value != parser.get_default(key) for key, value
                           in vars(args).items() if key not in ("out",
                                                                "remove")):
        parser.error("--remove takes nothing but OUT")
    if not args.remove and not args.names:
        parser.error("name at least one reviewer")
    return args


def main(argv=None):
    try:
        args = parse(argv)
        if args.remove:
            remove(args.out)
        else:
            stage(args)
    except Failure as e:
        print(f"review-stage: {e}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
