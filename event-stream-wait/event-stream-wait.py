#!/usr/bin/env python3
"""Waits until a stream of server-sent events reports a value other than
a given one, then prints that value and exits.

Usage: event-stream-wait.py URL PATH VALUE

PATH is a list of dot-separated keys that picks a string out of each
event's JSON data. README.md describes the details.
"""

import codecs
import http.client
import json
import re
import socket
import ssl
import sys
import time
import urllib.parse

USAGE = "usage: event-stream-wait.py URL PATH VALUE"
MAXIMUM_DELAY = 60.0
MINIMUM_DELAY = 0.01


def endpoint(url):
    """Returns the kind of connection, host, port and request target that
    a URL names, or exits with status 1 if it is not a valid http or https
    URL without a user name or password."""
    kinds = {"http": http.client.HTTPConnection, "https": http.client.HTTPSConnection}
    try:
        parts = urllib.parse.urlsplit(url)
        kind, port = kinds[parts.scheme], parts.port
    except (KeyError, ValueError):
        kind = None
    if (kind is None or not parts.hostname or "@" in parts.netloc
            or not url.isascii() or re.search(r"[\x00-\x20\x7f]", url)):
        sys.exit(f"event-stream-wait: {url} is not a valid http or https URL")
    query = "?" + parts.query if parts.query else ""
    return kind, parts.hostname, port, (parts.path or "/") + query


def connect(kind, host, port, target):
    """Opens the stream, and returns the response once the server has
    answered with an event stream."""
    connection = kind(host, port)
    connection.connect()
    # Notices within about a minute and a half that a connection died
    # without closing, as one does while the computer sleeps.
    connection.sock.setsockopt(socket.SOL_SOCKET, socket.SO_KEEPALIVE, 1)
    connection.sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_KEEPALIVE, 30)
    connection.sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_KEEPINTVL, 10)
    connection.sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_KEEPCNT, 6)
    connection.request("GET", target, headers={
        "Accept": "text/event-stream",
        "Cache-Control": "no-cache",
        "User-Agent": "event-stream-wait",
    })
    response = connection.getresponse()
    content_type = response.getheader("Content-Type", "")
    if 500 <= response.status <= 599:
        raise http.client.HTTPException(
            f"the server answered with status {response.status}")
    if response.status != 200:
        sys.exit(f"event-stream-wait: the server answered with status {response.status}")
    if content_type.split(";")[0].strip().lower() != "text/event-stream":
        sys.exit(f"event-stream-wait: the server answered with content type "
                 f"{content_type!r}, not text/event-stream")
    return response


def lines(chunks):
    """Splits a stream of bytes into lines of text. A line ends with a
    carriage return, a line feed, or both. A byte order mark at the start
    is dropped."""
    decoder = codecs.getincrementaldecoder("utf-8-sig")("replace")
    pending = ""
    after_carriage_return = False
    for chunk in chunks:
        text = decoder.decode(chunk)
        if after_carriage_return and text.startswith("\n"):
            text = text[1:]
            after_carriage_return = False
        if text:
            after_carriage_return = text.endswith("\r")
        *complete, pending = re.split(r"\r\n|\r|\n", pending + text)
        yield from complete


def events(chunks):
    """Reads server-sent events from a stream of bytes, and yields, for
    each line that ends an event or sets the delay before connecting
    again, a pair: the event's data or None, and the delay in seconds or
    None."""
    data = []
    for line in lines(chunks):
        if not line:
            if data:
                yield "\n".join(data), None
            data = []
            continue
        name, _, value = line.partition(":")
        value = value.removeprefix(" ")
        if name == "data":
            data.append(value)
        elif name == "retry" and value.isascii() and value.isdigit():
            yield None, int(value) / 1000


def pick(data, path):
    """Returns the string at a path in JSON text, or None."""
    try:
        value = json.loads(data)
    except ValueError:
        return None
    for key in path:
        if isinstance(value, dict) and key in value:
            value = value[key]
        elif (isinstance(value, list) and key.isascii() and key.isdigit()
              and str(int(key)) == key and int(key) < len(value)):
            value = value[int(key)]
        else:
            return None
    return value if isinstance(value, str) else None


def wait(url, path, value):
    """Follows the stream until an event's string differs from value, and
    returns that string."""
    target = endpoint(url)
    base = delay = 3.0
    while True:
        try:
            with connect(*target) as response:
                for data, retry in events(iter(lambda: response.read1(65536), b"")):
                    if retry is not None:
                        base = min(max(retry, MINIMUM_DELAY), MAXIMUM_DELAY)
                        continue
                    # The server is sending events, so it is working again.
                    delay = base
                    picked = pick(data, path)
                    if picked not in (None, value):
                        return picked
            problem = "the server ended the stream"
        except ssl.SSLCertVerificationError as error:
            sys.exit(f"event-stream-wait: {error}")
        except (OSError, http.client.HTTPException) as error:
            problem = str(error) or type(error).__name__
        print(f"event-stream-wait: {problem}; connecting again in {delay:g}s",
              file=sys.stderr, flush=True)
        time.sleep(delay)
        delay = min(delay * 2, MAXIMUM_DELAY)


def main():
    if len(sys.argv) != 4:
        sys.exit(USAGE)
    url, path, value = sys.argv[1:]
    keys = path.split(".")
    if "" in keys:
        sys.exit(f"event-stream-wait: the path {path!r} has an empty key\n{USAGE}")
    sys.stdout.reconfigure(errors="backslashreplace")
    print(wait(url, keys, value), flush=True)


if __name__ == "__main__":
    main()
