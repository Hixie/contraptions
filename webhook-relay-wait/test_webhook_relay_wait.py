"""Tests for webhook-relay-wait. Each test runs the script against a local
fake relay that answers each connection with the next of a list of
scripted streams, over TLS, and checks what the script prints and how it
exits."""

import importlib.util
import json
import os
import signal
import socket
import ssl
import subprocess
import sys
import tempfile
import threading
import time
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
SCRIPT = os.path.join(HERE, "webhook-relay-wait.py")
CERTIFICATES = tempfile.TemporaryDirectory()


def server_context(authority, maximum_version=None):
    """Returns a TLS server context with a certificate for the local
    addresses, from a new certificate authority whose certificate is
    written to `authority`."""
    def openssl(*arguments):
        subprocess.run(["openssl", *arguments], check=True, capture_output=True)
    key, certificate = (os.path.join(CERTIFICATES.name, f"{os.path.basename(authority)}-server.{suffix}")
                        for suffix in ("key", "crt"))
    openssl("req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-384", "-noenc",
            "-days", "1", "-subj", "/CN=test authority", "-keyout", authority + ".key",
            "-out", authority, "-addext", "basicConstraints=critical,CA:TRUE",
            "-addext", "keyUsage=critical,keyCertSign")
    openssl("req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-384", "-noenc",
            "-days", "1", "-subj", "/CN=localhost", "-CA", authority, "-CAkey", authority + ".key",
            "-keyout", key, "-out", certificate,
            "-addext", "subjectAltName=DNS:localhost,IP:127.0.0.1,IP:::1",
            "-addext", "basicConstraints=critical,CA:FALSE",
            "-addext", "keyUsage=critical,digitalSignature", "-addext", "extendedKeyUsage=serverAuth")
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    if maximum_version:
        context.maximum_version = maximum_version
    context.load_cert_chain(certificate, key)
    return context


def setUpModule():
    global TRUSTED, UNTRUSTED, OLD
    # The script, and its copies that the tests run, trust only this
    # authority.
    os.environ["SSL_CERT_FILE"] = os.path.join(CERTIFICATES.name, "trusted")
    TRUSTED = server_context(os.environ["SSL_CERT_FILE"])
    UNTRUSTED = server_context(os.path.join(CERTIFICATES.name, "untrusted"))
    OLD = server_context(os.path.join(CERTIFICATES.name, "old"), ssl.TLSVersion.TLSv1_2)
    with open(os.environ["SSL_CERT_FILE"], "a") as trusted, \
            open(os.path.join(CERTIFICATES.name, "old")) as old:
        trusted.write(old.read())


def tearDownModule():
    CERTIFICATES.cleanup()


def frame(event, payload, delivery="d1", content_type="application/json",
          headers=""):
    """Returns a delivery as the relay frames it. A payload that is not
    bytes is written as JSON."""
    body = payload if isinstance(payload, bytes) else json.dumps(payload).encode()
    head = (f"POST /webhook HTTP/1.1\r\n"
            f"Host: relay.example\r\n"
            f"x-github-event: {event}\r\n"
            f"X-GitHub-Delivery: {delivery}\r\n"
            f"Content-Type: {content_type}\r\n"
            f"Content-Length: {len(body)}\r\n"
            f"{headers}\r\n").encode()
    return raw(head + body)


def raw(request):
    return len(request).to_bytes(4, "big") + request


class Relay:
    """Answers the nth connection with the nth stream, a list of byte
    strings to send one at a time over TLS with the server context `tls`,
    or without TLS if it is None, and then closes it. A stream of None
    closes the connection at once, before any handshake. A connection past
    the last stream kills the script, so that a script that connects
    more often than a test expects fails the test rather than waiting."""

    def __init__(self, streams, family=socket.AF_INET, port=0, tls="trusted"):
        self.tls = TRUSTED if tls == "trusted" else tls
        self.streams = list(streams)
        self.connections = 0
        # When the relay accepted each connection.
        self.accepted = []
        # The address of the connection that stops the relay.
        self.stopper = None
        # The script's process, once `started` is set.
        self.script = None
        self.started = threading.Event()
        host = "::1" if family == socket.AF_INET6 else "127.0.0.1"
        self.listener = socket.create_server((host, port), family=family)
        self.port = self.listener.getsockname()[1]
        self.address = f"[{host}]:{self.port}" if ":" in host else f"{host}:{self.port}"
        self.thread = threading.Thread(target=self.serve, daemon=True)
        self.thread.start()

    def serve(self):
        while True:
            connection, peer = self.listener.accept()
            with connection:
                if peer[:2] == self.stopper:
                    return
                self.accepted.append(time.monotonic())
                index = self.connections
                self.connections += 1
                if index == len(self.streams):
                    self.started.wait()
                    self.script.kill()
                if index < len(self.streams) and self.streams[index] is None:
                    continue
                try:
                    if self.tls:
                        stream = self.tls.wrap_socket(connection, server_side=True)
                    else:
                        # Reading what the script sends first means that
                        # closing the connection sends no reset, which could
                        # overtake the stream.
                        connection.recv(65536)
                        stream = connection
                    with stream:
                        for chunk in self.streams[index] if index < len(self.streams) else []:
                            stream.sendall(chunk)
                except OSError:
                    # The script closes its connection as soon as it has
                    # what it wants.
                    pass

    def stop(self):
        """Stops accepting connections, once it has accepted every one that
        came before a connection of its own."""
        host, port = self.listener.getsockname()[:2]
        with socket.socket(self.listener.family) as stopper:
            stopper.bind((host, 0))
            self.stopper = stopper.getsockname()[:2]
            stopper.connect((host, port))
        self.thread.join()
        self.listener.close()


def unwanted():
    """Returns a delivery that a script would take if it ignored its
    check, in tests where the check alone should end the wait."""
    return frame("push", {}, "unwanted")


def counting_check(file, needed):
    """Returns a check that records each run in a file, and is met on the
    run that brings the count to `needed`."""
    return ["sh", "-c", 'echo run >> "$0"; [ "$(wc -l < "$0")" -ge "$1" ]',
            file, str(needed)]


class WebhookRelayWaitTest(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.directory = directory.name

    def start(self, relay):
        self.addCleanup(relay.stop)
        return relay

    def launch(self, relay, arguments, **options):
        """Starts the script with the arguments, in which RELAY stands for
        the fake relay's address and PORT for its port."""
        relay.script = subprocess.Popen(
            [sys.executable, SCRIPT,
             *(a.replace("RELAY", relay.address).replace("PORT", str(relay.port))
               for a in arguments)],
            text=True, **options)
        relay.started.set()
        return relay.script

    def run_script(self, streams, *arguments, family=socket.AF_INET, tls="trusted"):
        """Runs the script to the end against a fake relay that answers
        with the streams, and returns its result and how many times it
        connected."""
        relay = Relay(streams, family, tls=tls)
        try:
            pipe = subprocess.PIPE
            with self.launch(relay, arguments, stdin=pipe, stdout=pipe, stderr=pipe) as process:
                stdout, stderr = process.communicate("from the caller\n")
        finally:
            # Stopping accepts every connection the script made first, so
            # the count is complete.
            relay.stop()
        self.accepted = relay.accepted
        return (subprocess.CompletedProcess(process.args, process.returncode, stdout, stderr),
                relay.connections)

    def count(self, file):
        with open(file) as runs:
            return len(runs.readlines())

    def test_prints_the_id_of_the_first_matching_delivery(self):
        result, connections = self.run_script([[
            frame("pull_request", {"action": "closed"}, "d1"),
            frame("push", {"ref": "refs/heads/other"}, "d2"),
            frame("push", {"ref": "refs/heads/main",
                           "repository": {"full_name": "OWNER/OTHER"}}, "d3"),
            frame("push", {"ref": "refs/heads/main",
                           "repository": {"full_name": "OWNER/REPO"}}, "d4"),
            frame("push", {"ref": "refs/heads/main",
                           "repository": {"full_name": "OWNER/REPO"}}, "d5"),
        ]], "RELAY", "push", "ref=refs/heads/main", "repository.full_name=OWNER/REPO")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, "d4\n")
        self.assertEqual(result.stderr, "")
        self.assertEqual(connections, 1)

    def test_without_filters_takes_any_delivery_of_the_event(self):
        result, _ = self.run_script([[
            frame("pushes", {}, "d1"),
            frame("Push", {}, "d2"),
            frame("push", {}, "d3"),
        ]], "RELAY", "push")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, "d3\n")

    def test_compares_numbers_booleans_and_null_as_json_text(self):
        def payload(number="12", merged="true", milestone="null",
                    labels='["bug", 1.50]'):
            return (f'{{"number": {number}, "pull_request": {{"merged": {merged}, '
                    f'"milestone": {milestone}, "labels": {labels}}}}}').encode()
        filters = ["number=12", "pull_request.merged=true",
                   "pull_request.milestone=null", "pull_request.labels.1=1.50"]
        streams = [[frame("pull_request", body, f"d{index}") for index, body in enumerate([
            payload(number="12.0"),
            payload(merged="false"),
            payload(merged="1"),
            payload(milestone="{}"),
            payload(milestone='"nil"'),
            payload(labels='["bug", 1.5]'),
            payload(labels='["bug"]'),
        ])]]
        for last in [payload(), payload(number='"12"', merged='"true"',
                                        milestone='"null"', labels='["bug", "1.50"]')]:
            streams[0].append(frame("pull_request", last, "last"))
            result, _ = self.run_script(streams, "RELAY", "pull_request", *filters)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(result.stdout, "last\n")
            streams[0].pop()

    def test_never_matches_objects_or_arrays(self):
        result, _ = self.run_script([[
            frame("push", {"commits": []}, "d1"),
            frame("push", {"commits": {}}, "d2"),
            frame("push", {"commits": "[]"}, "d3"),
        ]], "RELAY", "push", "commits=[]")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, "d3\n")

    def test_reads_only_plain_numbers_as_array_indices(self):
        for key in ["01", "\u00b2", "\u0661", "+1", " 1", "1" * 5000]:
            result, _ = self.run_script([[
                frame("push", {"labels": ["a", "b"]}, "d1"),
                frame("push", {"labels": {key: "b"}}, "d2"),
            ]], "RELAY", "push", f"labels.{key}=b")
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(result.stdout, "d2\n", key)

    def test_takes_everything_after_the_first_equals_sign_as_the_value(self):
        result, _ = self.run_script([[
            frame("push", {"head_commit": {"message": "a"}}, "d1"),
            frame("push", {"head_commit": {"message": "a=b"}}, "d2"),
        ]], "RELAY", "push", "head_commit.message=a=b")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, "d2\n")

    def test_reads_form_bodies_and_headers_in_any_case(self):
        form = "payload=" + json.dumps({"ref": "refs/heads/main"}).replace(
            " ", "+").replace("/", "%2F")
        request = ("POST /webhook HTTP/1.1\r\n"
                   "X-GITHUB-EVENT: push\r\n"
                   "x-github-delivery: d2\r\n"
                   "Via: 1.1 proxy.example\r\n"
                   "X-Forwarded-For: 192.0.2.1\r\n"
                   "CONTENT-TYPE: application/x-www-form-urlencoded\r\n"
                   "\r\n" + form).encode()
        result, _ = self.run_script([[
            frame("push", b"payload=%7B%22ref%22%3A%22refs%2Fheads%2Fother%22%7D", "d1",
                  content_type="application/x-www-form-urlencoded"),
            raw(request),
        ]], "RELAY", "push", "ref=refs/heads/main")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, "d2\n")

    def test_reads_deliveries_split_across_reads(self):
        # A delivery much larger than a connection's buffers arrives in
        # pieces, and so does a length sent in two parts.
        # The check, met on its second run, never reads the delivery it is
        # given.
        large = frame("push", {"ref": "refs/heads/main", "padding": "x" * (8 << 20)}, "d1")
        runs = os.path.join(self.directory, "runs")
        result, _ = self.run_script([[large[:2], large[2:4], large[4:]]],
                                    "RELAY", "push", "ref=refs/heads/main", "--",
                                    "sh", "-c", '[ -e "$0" ] || { touch "$0"; exit 1; }', runs)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, "d1\n")

    def test_prints_an_empty_line_for_a_delivery_without_an_id(self):
        result, _ = self.run_script([[
            raw(b"POST /webhook HTTP/1.1\r\nX-GitHub-Event: push\r\n\r\n{}"),
        ]], "RELAY", "push")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, "\n")

    def test_ignores_deliveries_without_a_json_payload(self):
        result, _ = self.run_script([[
            raw(b""),
            raw(b"garbage"),
            raw(b"x" * (32 * 1024 * 1024)),
            raw(b"POST /webhook HTTP/1.1\r\nX-GitHub-Event: push\r\n"
                + b"X-Long: " + b"x" * 70000 + b"\r\n\r\n{}"),
            frame("push", b"not json", "d1"),
            frame("push", b"{\"ref\": \"\xff\"}", "d2"),
            frame("push", b"other=1", "d3",
                  content_type="application/x-www-form-urlencoded"),
            frame("push", b"payload=%7B&payload", "d4",
                  content_type="application/x-www-form-urlencoded"),
            frame("push", b"[" * 1000000, "d5"),
            frame("push", {}, "d6"),
        ]], "RELAY", "push")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, "d6\n")

    def test_prints_nothing_when_the_check_is_met_on_connecting(self):
        result, connections = self.run_script([[unwanted()]], "RELAY", "push", "--", "true")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, "")
        self.assertEqual(result.stderr, "")
        self.assertEqual(connections, 1)

    def test_runs_the_check_while_connected(self):
        # The check is met only if the script holds a connection to the
        # relay while the check runs.
        check = ["sh", "-c", 'lsof -a -p "$PPID" -iTCP:"$0" >/dev/null || exit 3']
        result, _ = self.run_script([[unwanted()]], "RELAY", "push", "--", *check, "PORT")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, "")
        # Run without such a connection, the same check fails.
        unconnected = subprocess.run([*check, "1"], capture_output=True)
        self.assertEqual(unconnected.returncode, 3)

    def test_probes_a_quiet_connection(self):
        # The first probe goes after 30 seconds of quiet, the next ones 10
        # seconds apart, and the sixth unanswered one ends the connection.
        spec = importlib.util.spec_from_file_location("webhook_relay_wait", SCRIPT)
        script = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(script)
        idle = getattr(socket, "TCP_KEEPIDLE", getattr(socket, "TCP_KEEPALIVE", 0x10))
        relay = self.start(Relay([[]]))
        with script.connect("127.0.0.1", relay.port) as connection:
            self.assertNotEqual(connection.getsockopt(socket.SOL_SOCKET, socket.SO_KEEPALIVE), 0)
            self.assertEqual([connection.getsockopt(socket.IPPROTO_TCP, option) for option
                              in (idle, socket.TCP_KEEPINTVL, socket.TCP_KEEPCNT)],
                             [30, 10, 6])

    def test_runs_the_check_after_each_matching_delivery(self):
        runs = os.path.join(self.directory, "runs")
        result, _ = self.run_script([[
            frame("push", {"ref": "refs/heads/other"}, "d1"),
            frame("push", {"ref": "refs/heads/main"}, "d2"),
            frame("pull_request", {"ref": "refs/heads/main"}, "d3"),
            frame("push", {"ref": "refs/heads/main"}, "d4"),
            frame("push", {"ref": "refs/heads/main"}, "d5"),
        ]], "RELAY", "push", "ref=refs/heads/main", "--", *counting_check(runs, 3))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, "d4\n")
        self.assertEqual(self.count(runs), 3)

    def test_gives_the_check_each_matching_payload(self):
        # Each run appends its input and a line feed to a file. The first
        # run, straight after connecting, has no input.
        runs = os.path.join(self.directory, "runs")
        form = b"payload=%7B%22ref%22%3A+%22refs%2Fheads%2Fmain%22%2C+%22n%22%3A+2%7D"
        result, _ = self.run_script([[
            frame("push", b'{"ref": "refs/heads/main", "size": 1.50}', "d1"),
            frame("push", b'{"ref": "refs/heads/other"}', "d2"),
            frame("push", form, "d3", content_type="application/x-www-form-urlencoded"),
            unwanted(),
        ]], "RELAY", "push", "ref=refs/heads/main", "--", "sh", "-c",
            'cat >> "$0"; echo >> "$0"; [ "$(wc -l < "$0")" -ge 3 ]', runs)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, "d3\n")
        with open(runs) as inputs:
            self.assertEqual(inputs.read(), '\n{"ref": "refs/heads/main", "size": 1.50}\n'
                                            '{"ref": "refs/heads/main", "n": 2}\n')

    def test_sends_the_check_output_to_standard_error(self):
        # The check reads nothing of the script's own standard input.
        result, _ = self.run_script([[unwanted()]], "RELAY", "push", "--",
                                    "sh", "-c", "cat; echo out; echo err >&2")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, "")
        self.assertEqual(result.stderr, "out\nerr\n")

    def test_exits_with_status_1_when_the_check_fails(self):
        for check, problem in [
                (["sh", "-c", "exit 2"], "the check exited with status 2"),
                (["sh", "-c", "exit 255"], "the check exited with status 255"),
                (["sh", "-c", "kill -TERM $$"], "the check was ended by signal 15"),
                ([os.path.join(self.directory, "missing")], "cannot run the check"),
                ([self.directory], "cannot run the check")]:
            result, _ = self.run_script([[]], "RELAY", "push", "--", *check)
            self.assertEqual(result.returncode, 1, check)
            self.assertEqual(result.stdout, "")
            self.assertIn(problem, result.stderr)
            self.assertNotIn("Traceback", result.stderr)
            self.assertNotIn("connecting again", result.stderr)
        # A check that fails after a delivery stops the wait too.
        runs = os.path.join(self.directory, "runs")
        result, _ = self.run_script(
            [[frame("push", {}, "d1")]], "RELAY", "push", "--", "sh", "-c",
            'echo run >> "$0"; [ "$(wc -l < "$0")" -lt 2 ] || exit 4; exit 1', runs)
        self.assertEqual(result.returncode, 1)
        self.assertEqual(result.stdout, "")
        self.assertIn("the check exited with status 4", result.stderr)
        self.assertEqual(self.count(runs), 2)

    def test_runs_the_check_again_when_it_cannot_tell(self):
        # Each run records its input and exits with the next of the given
        # statuses. A check that could not tell is run again on the same
        # input, on the same connection.
        runs = os.path.join(self.directory, "runs")
        check = ["sh", "-c", 'cat >> "$0"; echo >> "$0"; '
                 'exit "$(echo $1 | cut -d" " -f"$(wc -l < "$0" | tr -d " ")")"',
                 runs, "75 1 75 75 0"]
        result, connections = self.run_script([[
            frame("push", {"ref": "refs/heads/other"}, "d1"),
            frame("push", b'{"ref": "refs/heads/main"}', "d2"),
            unwanted(),
        ]], "RELAY", "push", "ref=refs/heads/main", "--", *check)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, "d2\n")
        self.assertEqual(connections, 1)
        self.assertEqual(result.stderr.splitlines(), [
            "webhook-relay-wait: the check could not tell (status 75); running it again in 3s",
            "webhook-relay-wait: the check could not tell (status 75); running it again in 3s",
            "webhook-relay-wait: the check could not tell (status 75); running it again in 6s",
        ])
        with open(runs) as inputs:
            self.assertEqual(inputs.read(), '\n\n' + '{"ref": "refs/heads/main"}\n' * 3)

    def test_connects_again_and_backs_off_until_a_delivery_arrives(self):
        # Each connection that ends without a delivery doubles the delay; a
        # delivery resets it. The check runs again after each connection,
        # since deliveries that arrive in between are missed. Each run
        # records how many TCP connections the script holds, which is one:
        # an ended connection is closed before the next is made.
        runs = os.path.join(self.directory, "runs")
        check = ["sh", "-c", 'lsof -a -p "$PPID" -iTCP -Fn | grep -c "^n" >> "$0"; '
                 '[ "$(wc -l < "$0")" -ge 5 ]', runs]
        result, connections = self.run_script([
            [],
            [frame("push", {}, "d1")[:-5]],
            [frame("push", {"ref": "refs/heads/other"}, "d2")],
            [frame("push", {"ref": "refs/heads/main"}, "d3")],
        ], "RELAY", "push", "ref=refs/heads/main", "--", *check)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, "d3\n")
        self.assertEqual(connections, 4)
        with open(runs) as counts:
            self.assertEqual(counts.read().split(), ["1"] * 5)
        self.assertEqual(result.stderr.splitlines(), [
            "webhook-relay-wait: the relay ended the stream; connecting again in 3s",
            "webhook-relay-wait: the relay ended the stream partway through a delivery; "
            "connecting again in 6s",
            "webhook-relay-wait: the relay ended the stream; connecting again in 3s",
        ])
        # The relay may accept a connection a moment after the script makes
        # it, so each gap may fall short of the delay by that moment.
        gaps = [later - earlier for earlier, later in zip(self.accepted, self.accepted[1:])]
        self.assertEqual(len(gaps), 3)
        for gap, delay in zip(gaps, [3, 6, 3]):
            self.assertGreater(gap, delay - 0.1)
            self.assertLess(gap, delay * 2)

    def test_connects_again_after_a_partial_length(self):
        result, connections = self.run_script([[b"\x00\x00"]], "RELAY", "push")
        self.assertEqual(result.returncode, -signal.SIGKILL)
        self.assertEqual(connections, 2)
        self.assertEqual(result.stderr, "webhook-relay-wait: the relay ended the stream "
                                        "partway through a delivery; connecting again in 3s\n")

    def test_waits_for_a_relay_that_cannot_be_reached(self):
        with socket.socket() as probe:
            probe.bind(("127.0.0.1", 0))
            port = probe.getsockname()[1]
        with subprocess.Popen([sys.executable, SCRIPT, f"localhost:{port}", "push"],
                              stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                              text=True) as process:
            line = process.stderr.readline()
            self.assertRegex(line, r"^webhook-relay-wait: .*refused.*; "
                                   r"connecting again in 3s\n$")
            relay = self.start(Relay([[frame("push", {}, "d1")]], port=port))
            relay.script = process
            relay.started.set()
            self.assertEqual(process.stdout.read(), "d1\n")
        self.assertEqual(process.returncode, 0)

    def test_connects_to_bracketed_ipv6_addresses(self):
        result, _ = self.run_script([[frame("push", {}, "d1")]], "RELAY", "push",
                                    family=socket.AF_INET6)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, "d1\n")

    def test_exits_with_status_1_for_a_length_no_delivery_has(self):
        # Were the script to connect again, the delivery on the second
        # connection would end the wait.
        too_long = (32 * 1024 * 1024 + 1).to_bytes(4, "big")
        result, connections = self.run_script(
            [[too_long], [frame("push", {}, "d1")]], "RELAY", "push")
        self.assertEqual(result.returncode, 1)
        self.assertEqual(result.stdout, "")
        self.assertIn("sent a length of 33554433 bytes, which no delivery has, "
                      "so it is not a webhook relay", result.stderr)
        self.assertNotIn("connecting again", result.stderr)
        self.assertEqual(connections, 1)

    def test_exits_with_status_1_for_a_relay_without_trusted_tls_1_3(self):
        # Were the script to connect again, the delivery on the second
        # connection would end the wait. A relay without TLS, such as one
        # given the address of a plain port, shows itself when it sends
        # its first delivery.
        for name, tls in [("no TLS", None), ("an unknown authority's certificate", UNTRUSTED),
                          ("TLS 1.2", OLD)]:
            result, connections = self.run_script(
                [[frame("push", {}, "d1")], [frame("push", {}, "d2")]], "RELAY", "push", tls=tls)
            self.assertEqual(result.returncode, 1, name)
            self.assertEqual(result.stdout, "", name)
            self.assertIn("did not complete a TLS 1.3 handshake as a webhook relay", result.stderr, name)
            # Only a certificate from an unknown authority fails verification.
            self.assertEqual("certificate verify failed" in result.stderr, tls is UNTRUSTED, name)
            self.assertNotIn("connecting again", result.stderr, name)
            self.assertNotIn("Traceback", result.stderr, name)
            self.assertEqual(connections, 1, name)

    def test_connects_again_when_the_relay_closes_during_the_handshake(self):
        result, connections = self.run_script([None, [frame("push", {}, "d1")]], "RELAY", "push")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, "d1\n")
        self.assertEqual(connections, 2)
        self.assertRegex(result.stderr, r"^webhook-relay-wait: .*; connecting again in 3s\n$")

    def test_checks_a_fully_qualified_name_against_the_certificate(self):
        result, _ = self.run_script([[frame("push", {}, "d1")]], "localhost.:PORT", "push")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, "d1\n")

    def test_refuses_bad_arguments(self):
        # A script that took one of these would connect, or say on its first
        # line of standard error that it will try again, instead of exiting.
        for family, arguments, problem in [
                (socket.AF_INET, [], "usage:"),
                (socket.AF_INET, ["RELAY"], "usage:"),
                (socket.AF_INET, ["RELAY", "--", "true"], "usage:"),
                (socket.AF_INET, ["RELAY", "push", "ref"], "'ref' is not PATH=VALUE"),
                (socket.AF_INET, ["RELAY", "push", "a..b=1"], "empty key"),
                (socket.AF_INET, ["RELAY", "push", "a.=1"], "empty key"),
                (socket.AF_INET, ["RELAY", "push", "=1"], "empty key"),
                (socket.AF_INET, ["RELAY", "push", "--"], "no check command follows --"),
                (socket.AF_INET, ["relay.example", "push"], "not a valid HOST:PORT"),
                (socket.AF_INET, [":PORT", "push"], "not a valid HOST:PORT"),
                (socket.AF_INET, ["[]:PORT", "push"], "not a valid HOST:PORT"),
                (socket.AF_INET, ["127.0.0.1:http", "push"], "not a valid HOST:PORT"),
                (socket.AF_INET, ["127.0.0.1:0", "push"], "not a valid HOST:PORT"),
                (socket.AF_INET, ["127.0.0.1:65536", "push"], "not a valid HOST:PORT"),
                (socket.AF_INET, ["127.0.0.1:\u0661", "push"], "not a valid HOST:PORT"),
                (socket.AF_INET, ["127.0.0.1 :PORT", "push"], "not a valid HOST:PORT"),
                (socket.AF_INET, ["relay..example:PORT", "push"], "not a valid HOST:PORT"),
                (socket.AF_INET, ["x" * 64 + ".example:PORT", "push"], "not a valid HOST:PORT"),
                (socket.AF_INET, ["[127.0.0.1:PORT", "push"], "not a valid HOST:PORT"),
                (socket.AF_INET, ["127.0.0.1]:PORT", "push"], "not a valid HOST:PORT"),
                (socket.AF_INET6, ["[::1]", "push"], "not a valid HOST:PORT"),
                (socket.AF_INET6, ["[[::1]]:PORT", "push"], "not a valid HOST:PORT"),
                (socket.AF_INET, ["[127.0.0.1]:PORT", "push"], "not a valid HOST:PORT"),
                (socket.AF_INET, ["relay.example/:PORT", "push"], "not a valid HOST:PORT"),
                (socket.AF_INET, ["user@relay.example:PORT", "push"], "not a valid HOST:PORT"),
                (socket.AF_INET, ["[relay.example]:PORT", "push"], "not a valid HOST:PORT"),
                (socket.AF_INET, ["127.0.0.1:" + "1" * 5000, "push"], "not a valid HOST:PORT"),
                (socket.AF_INET6, ["[zz:zz]:PORT", "push"], "not a valid HOST:PORT"),
                (socket.AF_INET6, ["::1:PORT", "push"], "not a valid HOST:PORT")]:
            relay = Relay([], family)
            try:
                with self.launch(relay, arguments, stdin=subprocess.DEVNULL,
                                 stdout=subprocess.DEVNULL, stderr=subprocess.PIPE) as process:
                    line = process.stderr.readline()
                    if "connecting again" in line:
                        process.kill()
                    rest = process.stderr.read()
            finally:
                relay.stop()
            self.assertIn(problem, line, arguments)
            self.assertEqual(process.returncode, 1, arguments)
            self.assertNotIn("Traceback", rest)
            self.assertEqual(relay.connections, 0)

    def test_accepts_names_that_need_encoding_or_end_in_a_dot(self):
        # No name under .invalid resolves, so the script says that it will
        # try again.
        for host in ["b\u00fccher.invalid.", "relay.invalid."]:
            with subprocess.Popen([sys.executable, SCRIPT, f"{host}:8081", "push"],
                                  stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                                  stderr=subprocess.PIPE, text=True) as process:
                line = process.stderr.readline()
                process.kill()
            self.assertIn("; connecting again in 3s", line, host)


if __name__ == "__main__":
    unittest.main()
