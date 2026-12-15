"""Tests for stop-own. They start real processes and run the script on
them, under a temporary HOME that holds a fake ~/dev/commonfabric.

Each test process prints its PID, then blocks reading its standard
input. When the test closes that input, the process prints "exited" and
exits; a process that was signalled first dies without printing it."""

import os
import re
import signal
import subprocess
import sys
import tempfile
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
SCRIPT = os.path.join(HERE, "stop-own.py")

SLEEPER = ("import os, sys; print(os.getpid(), flush=True); "
           "sys.stdin.read(); print('exited', flush=True)")

# Starts argv[3:] in directory argv[2], then waits for it if argv[1] is
# "wait" or exits at once if it is "orphan".
LAUNCHER = ("import os, subprocess, sys; "
            "env = dict(os.environ); "
            "arg = env.pop('_TEST_CHILD_ANTIGRAVITY_ID', ''); "
            "(env.pop('ANTIGRAVITY_CONVERSATION_ID', None) if arg == '-' "
            "else env.update(ANTIGRAVITY_CONVERSATION_ID=arg)) if arg else None; "
            "p = subprocess.Popen(sys.argv[3:], cwd=sys.argv[2], env=env); "
            "sys.argv[1] == 'wait' and p.wait()")

SESSION_ENV_VARS = ("CLAUDE_PID", "CLAUDE_CODE_SESSION_ID",
                    "ANTIGRAVITY_CONVERSATION_ID")

# Two session IDs and the names the Claude desktop app gave their
# scratchpads' parent directories, under /private/tmp/claude-501/s/.
DESKTOP_NAMES = {
    "2b4da9f0-8d91-460e-bb0f-1e4867864630": "584712915585",
    "100a88b7-42d4-4de0-8c1e-13f8c1d56d22": "985900142153",
}
MY_SESSION, OTHER_SESSION = DESKTOP_NAMES

# Runs the script named by argv[1] with the remaining arguments, with
# every signal failing as it does for a process that root owns.
FAILING_KILL = """
import errno, os, runpy, sys
def kill(pid, sig):
    raise PermissionError(errno.EPERM, os.strerror(errno.EPERM))
os.kill = kill
sys.argv = sys.argv[1:]
runpy.run_path(sys.argv[0], run_name="__main__")
"""


class Process:
    """A test process, started directly, as the child of a launcher
    process (parent="wait"), or as an orphan (parent="orphan")."""

    def __init__(self, test, cwd, args=(), parent=None, child_cwd=None,
                 antigravity_id=None, child_antigravity_id="",
                 argv0=None, env=None):
        if argv0 is not None and parent is not None:
            raise ValueError("argv0 cannot be combined with parent")
        command = [argv0 if argv0 is not None else sys.executable,
                   "-c", SLEEPER, *args]
        executable = sys.executable if argv0 is not None else None
        if parent is not None:
            command = [sys.executable, "-c", LAUNCHER, parent,
                       child_cwd or cwd, *command]
        if env is None:
            env = {k: v for k, v in os.environ.items()
                   if k not in SESSION_ENV_VARS}
            if antigravity_id is not None:
                env["ANTIGRAVITY_CONVERSATION_ID"] = antigravity_id
        if child_antigravity_id:
            env = dict(env)
            env["_TEST_CHILD_ANTIGRAVITY_ID"] = child_antigravity_id
        self.proc = subprocess.Popen(command, executable=executable, cwd=cwd,
                                     env=env, stdin=subprocess.PIPE,
                                     stdout=subprocess.PIPE)
        self.output = None
        test.addCleanup(self.finish)
        self.pid = int(self.proc.stdout.readline())
        if parent == "orphan":
            self.proc.wait()
        self.launcher_pid = self.proc.pid if parent == "wait" else None

    def finish(self):
        """Lets the process exit, and returns whether it had been stopped
        by a signal before then."""
        if self.output is None:
            self.proc.stdin.close()
            self.output = self.proc.stdout.read()
            self.proc.stdout.close()
            self.proc.wait()
        return self.output == b""

    def parent_pid(self):
        return int(subprocess.run(["ps", "-o", "ppid=", "-p", str(self.pid)],
                                  capture_output=True, text=True,
                                  check=True).stdout)


class StopOwnTest(unittest.TestCase):

    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.home = os.path.realpath(temp.name)
        self.fabric = os.path.join(self.home, "dev", "commonfabric")
        self.mine = os.path.join(self.fabric, "labs", "E3")
        self.theirs = os.path.join(self.fabric, "labs", "E4")
        self.root = os.path.join(self.fabric, "labs", "root")
        self.elsewhere = os.path.join(self.home, "elsewhere")
        for path in (os.path.join(self.mine, "packages"), self.theirs,
                     self.root, self.elsewhere):
            os.makedirs(path)
        self.session_id = MY_SESSION

    def scratchpad(self, session_id, kind):
        """Returns the scratchpad of session_id for kind ("cli",
        "desktop", or "antigravity")."""
        if kind == "antigravity":
            parts = (".gemini", "antigravity", "brain", session_id, "scratch")
        elif kind == "desktop":
            parts = ("claude-501", "s", DESKTOP_NAMES[session_id], "scratchpad")
        else:
            parts = ("claude-501", "-proj", session_id, "scratchpad")
        path = os.path.join(self.home, *parts)
        os.makedirs(path, exist_ok=True)
        return path

    def environment(self, claude_pid=None, home=None, antigravity_id=None):
        env = {k: v for k, v in os.environ.items()
               if k not in SESSION_ENV_VARS}
        env["HOME"] = home or self.home
        if self.session_id is not None:
            env["CLAUDE_CODE_SESSION_ID"] = self.session_id
        if claude_pid is not None:
            env["CLAUDE_PID"] = str(claude_pid)
        if antigravity_id:
            env["ANTIGRAVITY_CONVERSATION_ID"] = antigravity_id
        return env

    def stop(self, *args, cwd=None, claude_pid=None, home=None,
             antigravity_id=None, kill_fails=False, merged=False):
        """Runs the script the way Claude Code or Antigravity does: under
        a shell that leads a new process group, with this test process
        standing in for the Claude process or shared Antigravity
        language server as that shell's parent."""
        script = ["-c", FAILING_KILL] if kill_fails else []
        return subprocess.run(
            ["sh", "-c", '"$@"; exit $?', "sh", sys.executable, *script,
             SCRIPT, *map(str, args)],
            cwd=cwd or self.elsewhere,
            env=self.environment(claude_pid, home, antigravity_id),
            start_new_session=True, stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT if merged else subprocess.PIPE, text=True)

    def assertRefused(self, result, process, cwd):
        self.assertIn(f"refused {process.pid}", result.stderr)
        self.assertIn(f"cwd: {cwd}", result.stderr)
        self.assertRegex(result.stderr, "command: .* -c " + re.escape(SLEEPER))
        self.assertFalse(process.finish())

    def test_descendant_of_claude_pid_is_stopped(self):
        # This test process stands in for the Claude process: it is an
        # ancestor of the script and of the child, but not of the orphan.
        child = Process(self, self.elsewhere)
        stranger = Process(self, self.elsewhere, parent="orphan")
        result = self.stop(child.pid, stranger.pid, claude_pid=os.getpid())
        self.assertEqual(result.returncode, 1)
        self.assertIn(f"sent SIGTERM to {child.pid} (descends from "
                      f"CLAUDE_PID {os.getpid()})", result.stdout)
        self.assertTrue(child.finish())
        self.assertRefused(result, stranger, self.elsewhere)

    def test_claude_pid_must_be_the_process_group_leaders_parent(self):
        # PID 1 and this process's parent are ancestors of the script,
        # but above the parent of its process group's leader.
        process = Process(self, self.mine)
        for claude_pid in (process.pid, "x", os.getppid(), 1):
            with self.subTest(claude_pid=claude_pid):
                result = self.stop(process.pid, cwd=self.mine,
                                   claude_pid=claude_pid)
                self.assertEqual(result.returncode, 2)
                self.assertIn(f"CLAUDE_PID {claude_pid} is not this "
                              "command's Claude Code process", result.stderr)
        self.assertFalse(process.finish())

    def test_claude_pid_is_never_pid_1(self):
        # An orphan that leads its own process group has PID 1 as the
        # leader's parent.
        runner = ("import os, subprocess, sys; os.setsid(); "
                  "sys.stdin.readline(); "
                  "r = subprocess.run(sys.argv[1:], stderr=subprocess.PIPE); "
                  "print(r.returncode, r.stderr.decode(), end='')")
        stranger = Process(self, self.elsewhere, parent="orphan")
        launcher = subprocess.Popen(
            [sys.executable, "-c", LAUNCHER, "orphan", self.elsewhere,
             sys.executable, "-c", runner, sys.executable, SCRIPT,
             str(stranger.pid)],
            env=self.environment(claude_pid=1), stdin=subprocess.PIPE,
            stdout=subprocess.PIPE, text=True)
        launcher.wait()
        launcher.stdin.close()
        output = launcher.stdout.read()
        launcher.stdout.close()
        self.assertRegex(output, "^2 (?s:.)*CLAUDE_PID 1 is not this "
                                 "command's Claude Code process")
        self.assertFalse(stranger.finish())

    def test_report_keeps_the_order_of_the_pids(self):
        mine = Process(self, self.mine)
        theirs = Process(self, self.theirs)
        result = self.stop(mine.pid, theirs.pid, cwd=self.mine, merged=True)
        self.assertEqual(result.returncode, 1)
        self.assertRegex(result.stdout, "^stop-own: sent SIGTERM to "
                                        f"{mine.pid} .*\n.*refused "
                                        f"{theirs.pid}")
        self.assertTrue(mine.finish())
        self.assertFalse(theirs.finish())

    def test_orphans_using_own_scratchpad_are_stopped(self):
        for kind in ("cli", "desktop", "antigravity"):
            with self.subTest(kind=kind):
                self.session_id = (
                    None if kind == "antigravity" else MY_SESSION)
                antigravity_id = (
                    MY_SESSION if kind == "antigravity" else None)
                mine, other = (self.scratchpad(session, kind)
                               for session in (MY_SESSION, OTHER_SESSION))
                nested_dir = os.path.join(mine, "nested")
                sibling_prefix = f"{mine}2"
                for path in (nested_dir, sibling_prefix):
                    os.makedirs(path, exist_ok=True)
                naming = Process(self, self.elsewhere,
                                 [os.path.join(mine, "log")], parent="orphan")
                inside = Process(self, mine, parent="orphan")
                nested = Process(self, nested_dir, parent="orphan")
                stranger = Process(self, self.elsewhere,
                                   [os.path.join(other, "log")],
                                   parent="orphan")
                outside = Process(self, other, parent="orphan")
                naming_prefix = Process(
                    self, self.elsewhere,
                    [os.path.join(sibling_prefix, "log")], parent="orphan")
                prefix_only = Process(self, sibling_prefix, parent="orphan")
                self.assertEqual(naming.parent_pid(), 1)
                result = self.stop(naming.pid, inside.pid, nested.pid,
                                   stranger.pid, outside.pid,
                                   naming_prefix.pid, prefix_only.pid,
                                   antigravity_id=antigravity_id)
                self.assertEqual(result.returncode, 1)
                self.assertIn(f"sent SIGTERM to {naming.pid} (command line "
                              "names this session's scratchpad)",
                              result.stdout)
                for process in (inside, nested):
                    self.assertIn(f"sent SIGTERM to {process.pid} (runs in "
                                  "this session's scratchpad)", result.stdout)
                for process in (naming, inside, nested):
                    self.assertTrue(process.finish())
                self.assertRefused(result, stranger, self.elsewhere)
                self.assertRefused(result, outside, other)
                self.assertRefused(result, naming_prefix, self.elsewhere)
                self.assertRefused(result, prefix_only, sibling_prefix)

    def test_desktop_scratchpad_ignores_the_session_ids_case(self):
        self.session_id = MY_SESSION.upper()
        process = Process(self, self.scratchpad(MY_SESSION, "desktop"),
                          parent="orphan")
        result = self.stop(process.pid)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue(process.finish())

    def test_scratchpads_count_only_with_a_session_id(self):
        self.session_id = None
        for kind in ("cli", "desktop", "antigravity"):
            with self.subTest(kind=kind):
                directory = self.scratchpad(MY_SESSION, kind)
                process = Process(self, directory, parent="orphan")
                result = self.stop(process.pid)
                self.assertEqual(result.returncode, 1)
                self.assertRefused(result, process, directory)

    def test_home_reached_through_a_symbolic_link(self):
        link = os.path.join(self.elsewhere, "home")
        os.symlink(self.home, link)
        process = Process(self, self.mine)
        result = self.stop(process.pid, cwd=self.mine, home=link)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue(process.finish())

    def test_process_in_own_worktree_is_stopped(self):
        process = Process(self, self.mine)
        result = self.stop(process.pid,
                           cwd=os.path.join(self.mine, "packages"))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(f"sent SIGTERM to {process.pid} (runs in {self.mine})",
                      result.stdout)
        self.assertTrue(process.finish())

    def test_process_in_another_worktree_is_refused(self):
        same_code_other_repo = os.path.join(self.fabric, "loom", "E3")
        os.makedirs(same_code_other_repo)
        prefix = os.path.join(self.fabric, "labs", "E")
        os.makedirs(prefix)
        for caller_cwd, process_cwd in ((self.mine, self.theirs),
                                        (self.mine, same_code_other_repo),
                                        (prefix, self.mine)):
            with self.subTest(caller_cwd=caller_cwd, process_cwd=process_cwd):
                process = Process(self, process_cwd)
                result = self.stop(process.pid, cwd=caller_cwd)
                self.assertEqual(result.returncode, 1)
                self.assertEqual(result.stdout, "")
                self.assertRefused(result, process, process_cwd)

    def test_worktree_counts_only_for_a_caller_inside_it(self):
        process = Process(self, self.mine)
        result = self.stop(process.pid, cwd=self.elsewhere)
        self.assertEqual(result.returncode, 1)
        self.assertRefused(result, process, self.mine)

    def test_main_worktree_and_fabric_directory_never_count(self):
        for directory in (self.root, self.fabric):
            with self.subTest(directory=directory):
                process = Process(self, directory)
                result = self.stop(process.pid, cwd=directory)
                self.assertEqual(result.returncode, 1)
                self.assertRefused(result, process, directory)

    def test_tree_stops_descendants(self):
        process = Process(self, self.mine, parent="wait")
        result = self.stop("--tree", process.launcher_pid, cwd=self.mine)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(f"sent SIGTERM to {process.launcher_pid}", result.stdout)
        self.assertIn(f"sent SIGTERM to {process.pid}", result.stdout)
        self.assertTrue(process.finish())

    def test_without_tree_descendants_are_left(self):
        process = Process(self, self.mine, parent="wait")
        result = self.stop(process.launcher_pid, cwd=self.mine)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertNotIn(str(process.pid), result.stdout)
        self.assertFalse(process.finish())

    def test_tree_judges_each_descendant(self):
        process = Process(self, self.mine, parent="wait",
                          child_cwd=self.theirs)
        result = self.stop("--tree", process.launcher_pid, cwd=self.mine)
        self.assertEqual(result.returncode, 1)
        self.assertIn(f"sent SIGTERM to {process.launcher_pid}", result.stdout)
        self.assertRefused(result, process, self.theirs)

    def test_never_signals_its_own_ancestors(self):
        # In the worktree case the shell runs in the caller's worktree;
        # in the Antigravity case the non-platform parent carries
        # ANTIGRAVITY_CONVERSATION_ID in KERN_PROCARGS2. Both would be
        # accepted if not for ancestor protection.
        cases = (
            ("worktree", ["sh", "-c", '"$0" "$1" $$; echo "rc=$?"',
                          sys.executable, SCRIPT],
             self.mine, self.environment(), r"  cwd: .*\n  command: sh -c "),
            ("antigravity",
             [sys.executable, "-c",
              "import os, subprocess, sys; "
              "r = subprocess.run([sys.executable, sys.argv[1], "
              "str(os.getpid())], stderr=subprocess.PIPE); "
              "print(f'rc={r.returncode}'); "
              "sys.stderr.buffer.write(r.stderr)", SCRIPT],
             self.elsewhere, self.environment(antigravity_id=MY_SESSION),
             r"  cwd: .*\n  command: .* -c "),
        )
        for kind, command, cwd, env, pattern in cases:
            with self.subTest(kind=kind):
                result = subprocess.run(command, cwd=cwd, env=env,
                                        capture_output=True, text=True)
                self.assertEqual(result.returncode, 0)
                self.assertEqual(result.stdout, "rc=1\n")
                self.assertRegex(
                    result.stderr,
                    r"refused \d+, which is running this command\n" + pattern)

    def test_unknown_pid_fails(self):
        gone = subprocess.Popen(["true"])
        gone.wait()
        result = self.stop(gone.pid)
        self.assertEqual(result.returncode, 1)
        self.assertIn(f"{gone.pid}: no such process", result.stderr)

    def test_unsignallable_pid_fails(self):
        process = Process(self, self.mine)
        result = self.stop(process.pid, cwd=self.mine, kill_fails=True)
        self.assertEqual(result.returncode, 1)
        self.assertIn(f"could not signal {process.pid}: Operation not "
                      "permitted", result.stderr)
        self.assertFalse(process.finish())

    def test_signal_option(self):
        process = Process(self, self.mine)
        result = self.stop("--signal", "KILL", process.pid, cwd=self.mine)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(f"sent SIGKILL to {process.pid}", result.stdout)
        self.assertTrue(process.finish())
        self.assertEqual(process.proc.returncode, -signal.SIGKILL)

    def test_unknown_signal_is_a_usage_error(self):
        result = self.stop("--signal", "BOGUS", os.getpid())
        self.assertEqual(result.returncode, 2)
        self.assertIn("unknown signal BOGUS", result.stderr)

    def test_antigravity_shared_parent_refuses_other_conversations(self):
        # This test process stands in for the single language_server shared
        # by all Antigravity conversations: parent PID ancestry must not
        # authorize sibling processes.
        self.session_id = None
        mine = Process(self, self.elsewhere, antigravity_id=MY_SESSION)
        orphan = Process(self, self.elsewhere, parent="orphan",
                         antigravity_id=MY_SESSION)
        theirs = Process(self, self.elsewhere, antigravity_id=OTHER_SESSION)
        unrelated = Process(self, self.elsewhere)
        result = self.stop(mine.pid, orphan.pid, theirs.pid, unrelated.pid,
                           antigravity_id=MY_SESSION)
        self.assertEqual(result.returncode, 1)
        for process in (mine, orphan):
            self.assertIn(
                f"sent SIGTERM to {process.pid} (carries "
                f"ANTIGRAVITY_CONVERSATION_ID {MY_SESSION})",
                result.stdout)
            self.assertTrue(process.finish())
        self.assertRefused(result, theirs, self.elsewhere)
        self.assertRefused(result, unrelated, self.elsewhere)

    def test_antigravity_cli_arg_outside_scratchpad_is_refused(self):
        self.session_id = None
        artifact = os.path.join(self.home, ".gemini", "antigravity", "brain",
                                MY_SESSION, "walkthrough.md")
        wrong_scratch = os.path.join(self.elsewhere, MY_SESSION, "scratch",
                                     "log")
        cases = (
            ([MY_SESSION], None),
            ([f"ANTIGRAVITY_CONVERSATION_ID={MY_SESSION}"], None),
            ([artifact], None),
            ([wrong_scratch], None),
            ([f"ANTIGRAVITY_CONVERSATION_ID={MY_SESSION}"], ""),
        )
        processes = [
            Process(self, self.elsewhere, args=args, argv0=argv0,
                    antigravity_id=OTHER_SESSION)
            for args, argv0 in cases
        ]
        result = self.stop(*(p.pid for p in processes),
                           antigravity_id=MY_SESSION)
        self.assertEqual(result.returncode, 1)
        self.assertEqual(result.stdout, "")
        for process in processes:
            self.assertRefused(result, process, self.elsewhere)

    def test_antigravity_procargs2_edge_cases(self):
        self.session_id = None
        empty_argv0 = Process(self, self.elsewhere, argv0="",
                              env={"ANTIGRAVITY_CONVERSATION_ID": MY_SESSION})
        empty_env = Process(self, self.elsewhere, env={})
        result = self.stop(empty_argv0.pid, empty_env.pid,
                           antigravity_id=MY_SESSION)
        self.assertEqual(result.returncode, 1)
        self.assertIn(
            f"sent SIGTERM to {empty_argv0.pid} (carries "
            f"ANTIGRAVITY_CONVERSATION_ID {MY_SESSION})",
            result.stdout)
        self.assertTrue(empty_argv0.finish())
        self.assertRefused(result, empty_env, self.elsewhere)

    def test_antigravity_worktree_check_still_applies(self):
        self.session_id = None
        in_mine = Process(self, self.mine)
        in_theirs = Process(self, self.theirs)
        result = self.stop(in_mine.pid, in_theirs.pid, cwd=self.mine,
                           antigravity_id=MY_SESSION)
        self.assertEqual(result.returncode, 1)
        self.assertIn(f"sent SIGTERM to {in_mine.pid} (runs in {self.mine})",
                      result.stdout)
        self.assertTrue(in_mine.finish())
        self.assertRefused(result, in_theirs, self.theirs)

    def test_antigravity_env_requires_conversation_id(self):
        self.session_id = None
        by_env = Process(self, self.elsewhere, antigravity_id=MY_SESSION)
        result = self.stop(by_env.pid)
        self.assertEqual(result.returncode, 1)
        self.assertRefused(result, by_env, self.elsewhere)

    def test_antigravity_tree_judges_each_descendant(self):
        self.session_id = None
        same_child = Process(self, self.elsewhere, parent="wait",
                             antigravity_id=MY_SESSION)
        other_child = Process(self, self.elsewhere, parent="wait",
                              antigravity_id=MY_SESSION,
                              child_antigravity_id=OTHER_SESSION)
        cleared_child = Process(self, self.elsewhere, parent="wait",
                                antigravity_id=MY_SESSION,
                                child_antigravity_id="-")
        result = self.stop("--tree", same_child.launcher_pid,
                           other_child.launcher_pid,
                           cleared_child.launcher_pid,
                           antigravity_id=MY_SESSION)
        self.assertEqual(result.returncode, 1)
        for p in (same_child, other_child, cleared_child):
            self.assertIn(f"sent SIGTERM to {p.launcher_pid}", result.stdout)
        self.assertIn(f"sent SIGTERM to {same_child.pid}", result.stdout)
        self.assertTrue(same_child.finish())
        self.assertRefused(result, other_child, self.elsewhere)
        self.assertRefused(result, cleared_child, self.elsewhere)


if __name__ == "__main__":
    unittest.main()
