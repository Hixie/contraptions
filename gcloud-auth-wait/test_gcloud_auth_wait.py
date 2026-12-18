import http.server
import os
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import unittest

SCRIPT = os.path.join(os.path.dirname(os.path.abspath(__file__)), "gcloud-auth-wait.py")

# Stands in for gcloud: logs its arguments, writes them to its standard
# error, and succeeds only for the kinds of credentials ("own" or
# "application-default") listed in the file named by WORKING. When
# LOGIN_DURING_CHECK names a file that does not exist yet, the first
# call instead creates it, makes both kinds work, rewrites the
# application default credentials, and fails.
FAKE_GCLOUD = """#!/bin/sh
echo "$*" >> "$GCLOUD_LOG"
echo "gcloud: $*" >&2
if [ -n "$LOGIN_DURING_CHECK" ] && [ ! -e "$LOGIN_DURING_CHECK" ]; then
  : > "$LOGIN_DURING_CHECK"
  echo "own application-default" > "$WORKING"
  echo login > "$CLOUDSDK_CONFIG/application_default_credentials.json"
  exit 1
fi
kind=own
[ "$2" = application-default ] && kind=application-default
case " $(cat "$WORKING") " in
  *" $kind "*) exit 0 ;;
esac
exit 1
"""

# Runs the script with the network change notification replaced by one
# that only the test posts, and Google's token server replaced by one
# that the test names.
LAUNCHER = """
import importlib.util, sys
spec = importlib.util.spec_from_file_location("gcloud_auth_wait", sys.argv[1])
module = importlib.util.module_from_spec(spec)
spec.loader.exec_module(module)
module.NETWORK_CHANGE = sys.argv[2]
module.TOKEN_SERVER = sys.argv[3]
sys.argv = [sys.argv[1], *sys.argv[4:]]
module.main()
"""

OWN = "gcloud's own credentials"
DEFAULT = "the application default credentials"
CHECK = ["auth print-access-token", "auth application-default print-access-token"]
USAGE = "usage: gcloud-auth-wait.py [--check | -h | --help]"


def not_working(*kinds):
    return f"gcloud-auth-wait: {' and '.join(kinds)} do not work"


def waiting(*kinds):
    return f"{not_working(*kinds)}; waiting for a login or a network change\n"


def unusable(reason, *kinds):
    return (f"{not_working(*kinds)}, and Google's token server cannot be used: {reason}; "
            "waiting for a login or a network change\n")


class GcloudAuthWaitTest(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = directory.name
        self.config = os.path.join(self.root, "config")
        self.database = os.path.join(self.config, "credentials.db")
        self.default = os.path.join(self.config, "application_default_credentials.json")
        self.log = os.path.join(self.root, "gcloud.log")
        # Created now, so that the stand-in for gcloud does not change a
        # directory that the script watches.
        open(self.log, "w").close()
        self.working = os.path.join(self.root, "working")
        self.notification = f"gcloud-auth-wait-test.{os.getpid()}.{id(self)}"
        self.refuse_connections()
        bin_directory = os.path.join(self.root, "bin")
        os.mkdir(bin_directory)
        gcloud = os.path.join(bin_directory, "gcloud")
        with open(gcloud, "w") as file:
            file.write(FAKE_GCLOUD)
        os.chmod(gcloud, 0o755)
        self.environment = {
            name: value for name, value in os.environ.items()
            if not name.startswith("CLOUDSDK_") and name != "GOOGLE_APPLICATION_CREDENTIALS"
            and not name.lower().endswith("_proxy")}
        # Keeps the system's proxy settings from applying to the
        # stand-in for Google's token server.
        self.environment["no_proxy"] = "*"
        self.environment.update(CLOUDSDK_CONFIG=self.config, GCLOUD_LOG=self.log,
                                WORKING=self.working,
                                PATH=bin_directory + os.pathsep + "/bin")

    def log_in(self, kinds, path):
        """Makes the given kinds of credentials work, then writes the file
        at path in place, as gcloud does."""
        with open(self.working, "w") as file:
            file.write(kinds)
        os.makedirs(self.config, exist_ok=True)
        with open(path, "w") as file:
            file.write("login")

    def start(self, working, files=True, prefix=(), arguments=()):
        with open(self.working, "w") as file:
            file.write(working)
        if files:
            os.makedirs(os.path.join(self.config, "configurations"))
            with open(os.path.join(self.config, "active_config"), "w") as file:
                file.write("default")
            for name in ["default", "login"]:
                open(os.path.join(self.config, "configurations", f"config_{name}"), "w").close()
            for path in [self.database, self.default]:
                with open(path, "w") as file:
                    file.write("before")
        process = subprocess.Popen([*prefix, *self.launch(*arguments)],
                                   env=self.environment,
                                   stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                                   text=True)
        self.addCleanup(process.wait)
        self.addCleanup(process.kill)
        self.addCleanup(process.stdout.close)
        self.addCleanup(process.stderr.close)
        return process

    def wait_for_line(self, process, line):
        """Reads the standard error of the script up to its next line of
        its own, which must be line."""
        while (read := process.stderr.readline()).startswith("gcloud: "):
            pass
        self.assertEqual(read, line)

    def assert_exits(self, process):
        """Checks that the script exits with status 0 after one more
        check, which writes nothing of its own."""
        self.assertEqual(process.wait(), 0)
        self.assertEqual(process.stdout.read(), "")
        self.assertEqual(process.stderr.read(), "".join(f"gcloud: {call}\n" for call in CHECK))

    def calls(self):
        with open(self.log) as file:
            return file.read().splitlines()

    def test_exits_at_once_when_both_kinds_of_credentials_work(self):
        process = self.start("own application-default")
        self.assert_exits(process)
        self.assertEqual(self.calls(), CHECK)

    def test_passes_gcloud_errors_through(self):
        process = self.start("")
        self.assertEqual(process.stderr.readline(), "gcloud: auth print-access-token\n")
        self.wait_for_line(process, waiting(OWN, DEFAULT))
        self.log_in("own application-default", self.default)
        self.assert_exits(process)

    def check_names(self, working, *failing):
        process = self.start(working)
        self.wait_for_line(process, waiting(*failing))
        self.log_in("own application-default", self.default)
        self.assert_exits(process)
        self.assertEqual(self.calls(), CHECK + CHECK)

    def test_names_both_kinds_of_credentials_when_neither_works(self):
        self.check_names("", OWN, DEFAULT)

    def test_names_the_application_default_credentials_when_they_do_not_work(self):
        self.check_names("own", DEFAULT)

    def test_names_gclouds_own_credentials_when_they_do_not_work(self):
        self.check_names("application-default", OWN)

    def test_keeps_waiting_until_both_kinds_of_credentials_work(self):
        process = self.start("")
        self.wait_for_line(process, waiting(OWN, DEFAULT))
        # Logging in for the application default credentials alone
        # leaves gcloud's own credentials broken.
        self.log_in("application-default", self.default)
        self.wait_for_line(process, waiting(OWN))
        # A plain gcloud auth login writes only the credential database.
        self.log_in("own application-default", self.database)
        self.assert_exits(process)
        self.assertEqual(self.calls(), CHECK * 3)

    def test_checks_again_when_the_account_or_configuration_changes(self):
        process = self.start("")
        self.wait_for_line(process, waiting(OWN, DEFAULT))
        # Logging in as another account sets it in the active
        # configuration.
        self.log_in("", os.path.join(self.config, "configurations", "config_default"))
        self.wait_for_line(process, waiting(OWN, DEFAULT))
        # Activating another configuration changes which file names the
        # account.
        self.log_in("", os.path.join(self.config, "active_config"))
        self.wait_for_line(process, waiting(OWN, DEFAULT))
        self.log_in("own application-default",
                    os.path.join(self.config, "configurations", "config_login"))
        self.assert_exits(process)
        self.assertEqual(self.calls(), CHECK * 4)

    def test_watches_the_configuration_named_by_cloudsdk_active_config_name(self):
        self.environment["CLOUDSDK_ACTIVE_CONFIG_NAME"] = "login"
        process = self.start("")
        self.wait_for_line(process, waiting(OWN, DEFAULT))
        self.log_in("own application-default",
                    os.path.join(self.config, "configurations", "config_login"))
        self.assert_exits(process)
        self.assertEqual(self.calls(), CHECK * 2)

    def test_watches_the_default_configuration_when_none_is_named(self):
        process = self.start("")
        self.wait_for_line(process, waiting(OWN, DEFAULT))
        os.remove(os.path.join(self.config, "active_config"))
        self.wait_for_line(process, waiting(OWN, DEFAULT))
        self.log_in("own application-default",
                    os.path.join(self.config, "configurations", "config_default"))
        self.assert_exits(process)
        self.assertEqual(self.calls(), CHECK * 3)

    def test_checks_again_when_the_network_configuration_changes(self):
        process = self.start("")
        self.wait_for_line(process, waiting(OWN, DEFAULT))
        subprocess.run(["notifyutil", "-p", self.notification], check=True)
        self.wait_for_line(process, waiting(OWN, DEFAULT))
        with open(self.working, "w") as file:
            file.write("own application-default")
        subprocess.run(["notifyutil", "-p", self.notification], check=True)
        self.assert_exits(process)
        self.assertEqual(self.calls(), CHECK * 3)

    def test_keeps_an_interrupt_ignored_when_it_starts_that_way(self):
        process = self.start("", prefix=["/bin/sh", "-c", 'trap "" INT; exec "$@"', "sh"])
        self.wait_for_line(process, waiting(OWN, DEFAULT))
        process.send_signal(signal.SIGINT)
        self.log_in("own application-default", self.default)
        self.assert_exits(process)

    def test_ends_quietly_on_an_interrupt(self):
        process = self.start("")
        self.wait_for_line(process, waiting(OWN, DEFAULT))
        process.send_signal(signal.SIGINT)
        self.assertEqual(process.wait(), -signal.SIGINT)
        self.assertEqual(process.stderr.read(), "")

    def test_keeps_waiting_after_the_credentials_are_revoked(self):
        process = self.start("")
        self.wait_for_line(process, waiting(OWN, DEFAULT))
        os.remove(self.default)
        self.wait_for_line(process, waiting(OWN, DEFAULT))
        self.log_in("own application-default", self.default)
        self.assert_exits(process)

    def test_keeps_waiting_after_the_credentials_are_moved_away(self):
        process = self.start("")
        self.wait_for_line(process, waiting(OWN, DEFAULT))
        os.rename(self.default, os.path.join(self.root, "moved.json"))
        self.wait_for_line(process, waiting(OWN, DEFAULT))
        self.log_in("own application-default", self.default)
        self.assert_exits(process)

    def test_watches_the_file_named_by_google_application_credentials(self):
        elsewhere = os.path.join(self.root, "elsewhere.json")
        self.environment["GOOGLE_APPLICATION_CREDENTIALS"] = elsewhere
        process = self.start("own")
        self.wait_for_line(process, waiting(DEFAULT))
        self.log_in("own application-default", elsewhere)
        self.assert_exits(process)

    def test_waits_for_the_configuration_directory_to_appear(self):
        process = self.start("", files=False)
        self.wait_for_line(process, waiting(OWN, DEFAULT))
        os.makedirs(self.config)
        self.wait_for_line(process, waiting(OWN, DEFAULT))
        self.log_in("own application-default", self.default)
        self.assert_exits(process)
        self.assertEqual(self.calls(), CHECK * 3)

    def test_notices_a_login_during_the_check(self):
        self.environment["LOGIN_DURING_CHECK"] = os.path.join(self.root, "logged-in")
        process = self.start("")
        self.wait_for_line(process, waiting(OWN))
        self.assert_exits(process)
        self.assertEqual(self.calls(), CHECK + CHECK)

    def run_with_working_credentials(self, *arguments):
        """Runs Python with the given arguments to completion, with
        credentials that work, so that a script that checks them instead
        of handling its arguments exits with status 0 and prints
        nothing."""
        with open(self.working, "w") as file:
            file.write("own application-default")
        return subprocess.run([sys.executable, *arguments], env=self.environment,
                              capture_output=True, text=True)

    def test_rejects_arguments(self):
        for arguments in [["now"], ["--help", "now"], ["now", "-h"], ["--HELP"],
                          ["--check", "--check"], ["--check", "-h"]]:
            with self.subTest(arguments=arguments):
                result = self.run_with_working_credentials(SCRIPT, *arguments)
                self.assertEqual(result.returncode, 1)
                self.assertEqual(result.stdout, "")
                self.assertEqual(result.stderr, USAGE + "\n")
        self.assertEqual(self.calls(), [])

    def launch(self, *arguments):
        return [sys.executable, "-c", LAUNCHER, SCRIPT, self.notification, self.token_server,
                *arguments]

    def serve_token_server(self):
        """Starts a stand-in for Google's token server. It answers each
        request with self.status, with a line that is not HTTP when that
        is None, or by resetting the connection when that is "reset", and
        records the path asked for in self.requests."""
        self.status, self.requests = 404, []
        test = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def do_GET(self):
                test.requests.append(self.path)
                if test.status is None:
                    self.wfile.write(b"not HTTP\r\n\r\n")
                    return
                if test.status == "reset":
                    self.connection.setsockopt(socket.SOL_SOCKET, socket.SO_LINGER,
                                               struct.pack("ii", 1, 0))
                    self.connection.close()
                    return
                self.send_response(test.status)
                self.send_header("Content-Length", "0")
                self.end_headers()

            def log_message(self, *arguments):
                pass

        server = http.server.HTTPServer(("127.0.0.1", 0), Handler)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        self.token_server = f"http://127.0.0.1:{server.server_port}/"

    def refuse_connections(self):
        """Points the script at a port on which nothing listens."""
        with socket.socket() as listener:
            listener.bind(("127.0.0.1", 0))
            self.token_server = f"http://127.0.0.1:{listener.getsockname()[1]}/"

    def check(self, working):
        return self.start(working, arguments=["--check"])

    def assert_needs_login(self, process, *kinds):
        self.wait_for_line(process, not_working(*kinds) + "\n")
        self.assertEqual(process.wait(), 3)
        self.assertEqual(process.stdout.read(), "")
        self.assertEqual(process.stderr.read(), "")

    def test_check_succeeds_when_both_kinds_of_credentials_work(self):
        self.serve_token_server()
        self.assert_exits(self.check("own application-default"))
        self.assertEqual(self.calls(), CHECK)
        self.assertEqual(self.requests, [])

    def check_needs_login(self, status, working, *failing):
        self.serve_token_server()
        self.status = status
        self.assert_needs_login(self.check(working), *failing)
        self.assertEqual(self.calls(), CHECK)
        self.assertEqual(self.requests, ["/"])

    def test_check_reports_a_needed_login_when_the_token_server_answers(self):
        self.check_needs_login(404, "", OWN, DEFAULT)

    def test_check_counts_a_successful_answer_as_the_token_server_answering(self):
        self.check_needs_login(200, "own", DEFAULT)

    def test_check_counts_a_client_error_as_the_token_server_answering(self):
        self.check_needs_login(400, "application-default", OWN)

    def test_check_notices_a_login_during_the_check(self):
        self.serve_token_server()
        self.environment["LOGIN_DURING_CHECK"] = os.path.join(self.root, "logged-in")
        process = self.check("")
        self.assertEqual(process.wait(), 0)
        self.assertEqual(process.stdout.read(), "")
        self.assertEqual(process.stderr.read(),
                         "".join(f"gcloud: {call}\n" for call in CHECK + CHECK))
        self.assertEqual(self.requests, ["/"])

    def test_check_waits_while_the_token_server_fails(self):
        self.serve_token_server()
        self.status = 503
        process = self.check("")
        self.wait_for_line(process, unusable("it answered with status 503", OWN, DEFAULT))
        self.status = None
        subprocess.run(["notifyutil", "-p", self.notification], check=True)
        self.wait_for_line(process, unusable("it did not answer in HTTP", OWN, DEFAULT))
        self.status = "reset"
        subprocess.run(["notifyutil", "-p", self.notification], check=True)
        self.wait_for_line(process, unusable("[Errno 54] Connection reset by peer", OWN, DEFAULT))
        self.status = 404
        subprocess.run(["notifyutil", "-p", self.notification], check=True)
        self.assert_needs_login(process, OWN, DEFAULT)
        self.assertEqual(self.requests, ["/"] * 4)

    def test_check_waits_while_the_token_server_is_unreachable(self):
        process = self.check("")
        self.wait_for_line(process, unusable("[Errno 61] Connection refused", OWN, DEFAULT))
        self.log_in("own application-default", self.default)
        self.assert_exits(process)

    def test_waits_without_asking_the_token_server(self):
        self.serve_token_server()
        process = self.start("")
        self.wait_for_line(process, waiting(OWN, DEFAULT))
        self.log_in("own application-default", self.default)
        self.assert_exits(process)
        self.assertEqual(self.requests, [])

    def test_check_reports_a_missing_gcloud_without_asking_the_token_server(self):
        self.serve_token_server()
        self.environment["PATH"] = "/bin"
        result = subprocess.run(self.launch("--check"), env=self.environment,
                                capture_output=True, text=True)
        self.assertEqual(result.returncode, 1)
        self.assertEqual(result.stderr,
                         "gcloud-auth-wait: cannot run gcloud: No such file or directory\n")
        self.assertEqual(self.requests, [])

    def test_explains_itself_when_asked_for_help(self):
        # -OO strips docstrings, which must not take the help with them.
        for arguments in [[SCRIPT, "--help"], [SCRIPT, "-h"], ["-OO", SCRIPT, "--help"]]:
            with self.subTest(arguments=arguments):
                result = self.run_with_working_credentials(*arguments)
                self.assertEqual(result.returncode, 0)
                self.assertTrue(result.stdout.startswith(USAGE + "\n\nWaits until gcloud can get"))
                self.assertEqual(result.stderr, "")
                # The help quotes every line the script writes of its own.
                help_lines = result.stdout.splitlines()
                for line in [waiting("KINDS").rstrip("\n"), not_working("KINDS"),
                             unusable("REASON", "KINDS").rstrip("\n"),
                             "gcloud-auth-wait: needs Python 3.10 or later",
                             "gcloud-auth-wait: cannot run gcloud: REASON",
                             "gcloud-auth-wait: cannot watch the network configuration"]:
                    self.assertIn(line, help_lines)
        self.assertEqual(self.calls(), [])

    def test_reports_a_missing_gcloud(self):
        self.environment["PATH"] = "/bin"
        result = subprocess.run([sys.executable, SCRIPT], env=self.environment,
                                capture_output=True, text=True)
        self.assertEqual(result.returncode, 1)
        self.assertEqual(result.stderr,
                         "gcloud-auth-wait: cannot run gcloud: No such file or directory\n")

    def test_reports_a_gcloud_that_cannot_run(self):
        os.chmod(os.path.join(self.root, "bin", "gcloud"), 0o644)
        result = subprocess.run([sys.executable, SCRIPT], env=self.environment,
                                capture_output=True, text=True)
        self.assertEqual(result.returncode, 1)
        self.assertEqual(result.stderr, "gcloud-auth-wait: cannot run gcloud: Permission denied\n")


if __name__ == "__main__":
    unittest.main()
