"""Tests for event-stream-wait. Each test runs the script against a local
HTTP server that answers each connection with the next of a list of
scripted responses, and checks what the script prints and how it exits.
Each scripted stream starts with "retry: 10" where it expects the script
to connect again, so that the script does so after 10 milliseconds."""

import http.server
import os
import re
import ssl
import subprocess
import sys
import tempfile
import threading
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
SCRIPT = os.path.join(HERE, "event-stream-wait.py")


def event(data):
    return b"data: " + data.encode() + b"\n\n"


class Server(http.server.ThreadingHTTPServer):
    """Answers the nth connection with the nth response, each a triple of
    status, content type, and a list of byte strings to send one at a
    time. A connection past the end of the list gets a 404 status, which
    makes the script exit."""

    scheme = "http"

    def __init__(self, responses):
        self.responses = list(responses)
        self.requests = []
        super().__init__(("127.0.0.1", 0), Handler)

    @property
    def url(self):
        return f"{self.scheme}://127.0.0.1:{self.server_address[1]}/events?x=1"

    def use_tls(self, certificate, key):
        context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        context.load_cert_chain(certificate, key)
        self.socket = context.wrap_socket(self.socket, server_side=True)
        self.scheme = "https"


class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.0"

    def do_GET(self):
        server = self.server
        server.requests.append((self.path, self.headers["Accept"],
                                self.headers["User-Agent"]))
        index = len(server.requests) - 1
        status, content_type, chunks = (server.responses[index]
                                        if index < len(server.responses)
                                        else (404, "text/plain", []))
        if status is None:
            # Not HTTP at all.
            self.wfile.write(b"".join(chunks))
            return
        self.send_response(status)
        self.send_header("Content-Type", content_type)
        self.end_headers()
        for chunk in chunks:
            self.wfile.write(chunk)
            self.wfile.flush()

    def log_message(self, *arguments):
        pass


class EventStreamWaitTest(unittest.TestCase):
    def run_script(self, responses, path="message.text", value="old", tls=None,
                   arguments=lambda url, path, value: [url, path, value]):
        server = Server(responses)
        if tls:
            server.use_tls(*tls)
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            result = subprocess.run([sys.executable, SCRIPT,
                                     *arguments(server.url, path, value)],
                                    capture_output=True, text=True)
        finally:
            server.shutdown()
            server.server_close()
        return result, server.requests

    def stream(self, *chunks):
        return 200, "text/event-stream; charset=utf-8", list(chunks)

    def test_prints_the_first_value_that_differs(self):
        result, requests = self.run_script([self.stream(
            event('{"message": {"text": "old"}}'),
            event('{"message": {"text": "new"}}'),
            event('{"message": {"text": "newer"}}'),
        )])
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, "new\n")
        self.assertEqual(requests,
                         [("/events?x=1", "text/event-stream", "event-stream-wait")])

    def test_ignores_events_without_a_string_at_the_path(self):
        result, _ = self.run_script([self.stream(
            event("not json"),
            event('{"message": null}'),
            event('{"message": {"text": 5}}'),
            event('{"other": {"text": "elsewhere"}}'),
            event('{"message": {"text": "\\u00e9t\\u00e9 \\ud83d\\ude00"}}'),
        )])
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, "été \U0001f600\n")

    def test_escapes_an_unpaired_surrogate(self):
        result, _ = self.run_script([self.stream(
            event('{"message": {"text": "\\ud800x"}}'),
        )])
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, "\\ud800x\n")

    def test_follows_array_indices(self):
        result, _ = self.run_script([self.stream(
            event('{"tags": {"1": "old"}}'),
            event('{"tags": ["a", "old"]}'),
            event('{"tags": ["a"]}'),
            event('{"tags": ["a", "b"]}'),
        )], path="tags.1")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, "b\n")
        # An index with a leading zero names only an object member.
        result, _ = self.run_script([self.stream(
            event('{"tags": ["a", "b"]}'),
            event('{"tags": {"01": "c"}}'),
        )], path="tags.01")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, "c\n")

    def test_connects_again_until_the_value_changes(self):
        result, requests = self.run_script([
            self.stream(b"retry: 10\n", event('{"message": {"text": "old"}}')),
            self.stream(b"retry: 10\n", event('{"message": {"text": "old"}}')),
            self.stream(event('{"message": {"text": "new"}}')),
        ])
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, "new\n")
        self.assertEqual(len(requests), 3)
        self.assertEqual(result.stderr.count("the server ended the stream"), 2)

    def test_connects_again_after_a_broken_answer(self):
        result, requests = self.run_script([
            self.stream(b"retry: 10\n", event('{"message": {"text": "old"}}')),
            (None, None, [b"garbage\r\n\r\n"]),
            self.stream(event('{"message": {"text": "new"}}')),
        ])
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, "new\n")
        self.assertEqual(len(requests), 3)
        self.assertIn("connecting again in 0.01s", result.stderr)
        self.assertIn("connecting again in 0.02s", result.stderr)

    def test_splits_lines_and_events_as_eventsource_does(self):
        # A byte order mark, comments, other fields, a field with no colon,
        # lines ending in CR, LF and CRLF, a CRLF split between chunks, a
        # character split between chunks, and data spread over lines.
        result, _ = self.run_script([self.stream(
            b"\xef\xbb\xbf: comment\r",
            b"event: update\nid: 7\ndata\r\n\r\n",
            b'data:{"message":\r',
            b'\ndata: {"text": "old"}}\n\n',
            b'data: {"message":\rdata: {"text": "caf\xc3',
            b'\xa9\\nbar"}}\r\n\r\n',
        )])
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, "café\nbar\n")

    def test_drops_an_unfinished_event_when_the_stream_ends(self):
        result, requests = self.run_script([
            self.stream(b"retry: 10\n", b'data: {"message": {"text": "lost"}}\n'),
            self.stream(event('{"message": {"text": "kept"}}')),
        ])
        self.assertEqual(result.stdout, "kept\n")
        self.assertEqual(len(requests), 2)

    def test_exits_with_status_1_for_a_status_other_than_200(self):
        result, requests = self.run_script([
            (404, "text/event-stream", [event('{"message": {"text": "new"}}')]),
        ])
        self.assertEqual(result.returncode, 1)
        self.assertEqual(result.stdout, "")
        self.assertIn("status 404", result.stderr)
        self.assertEqual(len(requests), 1)

    def test_exits_with_status_1_for_another_content_type(self):
        result, requests = self.run_script([
            (200, "application/json", [event('{"message": {"text": "new"}}')]),
        ])
        self.assertEqual(result.returncode, 1)
        self.assertEqual(result.stdout, "")
        self.assertIn("application/json", result.stderr)
        self.assertEqual(len(requests), 1)

    def test_backs_off_until_the_server_sends_something(self):
        # A stream that the server ends without sending an event counts as
        # a failure; one that carries an event resets the delay. Retry
        # values that are not whole numbers are ignored.
        result, requests = self.run_script([
            self.stream(b"retry: 10\n", event('{"message": {"text": "old"}}')),
            self.stream(b"retry: 10\nretry: 1.5\nretry: -1\nretry: abc\n"),
            (None, None, [b"garbage\r\n\r\n"]),
            self.stream(event('{"message": {"text": "old"}}')),
            (None, None, [b"garbage\r\n\r\n"]),
            self.stream(event('{"message": {"text": "new"}}')),
        ])
        self.assertEqual(result.stdout, "new\n")
        self.assertEqual(len(requests), 6)
        self.assertEqual(re.findall(r"again in (\S+)s", result.stderr),
                         ["0.01", "0.02", "0.04", "0.01", "0.02"])

    def test_waits_at_least_10_milliseconds(self):
        result, requests = self.run_script([
            self.stream(b"retry: 0\n", event('{"message": {"text": "old"}}')),
            (None, None, [b"garbage\r\n\r\n"]),
            self.stream(event('{"message": {"text": "new"}}')),
        ])
        self.assertEqual(result.stdout, "new\n")
        self.assertEqual(re.findall(r"again in (\S+)s", result.stderr), ["0.01", "0.02"])

    def test_ends_an_event_at_a_carriage_return_without_waiting(self):
        # The stream ends straight after the carriage return, so an event
        # held back for a possible line feed would be lost.
        result, requests = self.run_script([
            self.stream(b'data: {"message": {"text": "new"}}\r\r'),
        ])
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, "new\n")
        self.assertEqual(len(requests), 1)

    def test_takes_values_that_look_like_options(self):
        result, _ = self.run_script([self.stream(
            event('{"message": {"text": "-wip"}}'),
            event('{"message": {"text": "--"}}'),
        )], value="-wip")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, "--\n")

    def test_refuses_bad_arguments(self):
        for arguments, problem in [(lambda url, path, value: [url, path], "usage:"),
                                   (lambda url, path, value: [url, "a..b", value],
                                    "empty key"),
                                   (lambda url, path, value: [url, "a.", value],
                                    "empty key")]:
            result, requests = self.run_script([], arguments=arguments)
            self.assertEqual(result.returncode, 1)
            self.assertIn(problem, result.stderr)
            self.assertEqual(requests, [])

    def test_connects_again_after_a_server_error(self):
        result, requests = self.run_script([
            self.stream(b"retry: 10\n", event('{"message": {"text": "old"}}')),
            (503, "text/html", [event('{"message": {"text": "error page"}}')]),
            self.stream(event('{"message": {"text": "new"}}')),
        ])
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, "new\n")
        self.assertEqual(len(requests), 3)
        self.assertIn("status 503; connecting again in 0.02s", result.stderr)

    def test_exits_with_status_1_for_an_untrusted_certificate(self):
        with tempfile.TemporaryDirectory() as directory:
            certificate = os.path.join(directory, "certificate.pem")
            key = os.path.join(directory, "key.pem")
            subprocess.run(["openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes",
                            "-subj", "/CN=127.0.0.1", "-days", "1",
                            "-keyout", key, "-out", certificate],
                           check=True, capture_output=True)
            result, requests = self.run_script(
                [self.stream(event('{"message": {"text": "new"}}'))],
                tls=(certificate, key))
        self.assertEqual(result.returncode, 1)
        self.assertEqual(result.stdout, "")
        self.assertIn("CERTIFICATE_VERIFY_FAILED", result.stderr)
        self.assertNotIn("connecting again", result.stderr)
        self.assertEqual(requests, [])

    def test_refuses_invalid_urls(self):
        # Where the URL can name the test server, a URL that the script
        # wrongly accepted would get a 404 answer, not hang the test.
        for mangle in [lambda url: "ftp" + url.removeprefix("http"),
                       lambda url: "http:///events",
                       lambda url: url.replace("//", "//user@"),
                       lambda url: url.replace("/events", "/a b"),
                       lambda url: url.replace("/events", "/\u00e9"),
                       lambda url: "http://[::1/",
                       lambda url: "http://127.0.0.1:port/",
                       lambda url: "http://127.0.0.1:99999/"]:
            result, requests = self.run_script(
                [], arguments=lambda url, path, value: [mangle(url), path, value])
            self.assertEqual(result.returncode, 1)
            self.assertIn("not a valid http or https URL", result.stderr)
            self.assertNotIn("Traceback", result.stderr)
            self.assertEqual(requests, [])

if __name__ == "__main__":
    unittest.main()
