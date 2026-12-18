#!/usr/bin/env python3
"""Waits until a GitHub webhook relay delivers an event that matches a
filter and, if a check command is given, until the check says that the
condition it tests is met. Then prints the ID of the delivery that ended
the wait, if any, and exits.

Usage: webhook-relay-wait.py HOST:PORT EVENT [PATH=VALUE ...] [-- CHECK [ARGUMENT ...]]

README.md describes the details, including the relay's protocol.
"""

import http.client
import io
import ipaddress
import json
import re
import socket
import ssl
import subprocess
import sys
import time
import urllib.parse

USAGE = ("usage: webhook-relay-wait.py HOST:PORT EVENT [PATH=VALUE ...] "
         "[-- CHECK [ARGUMENT ...]]")
FIRST_DELAY = 3.0
MAXIMUM_DELAY = 60.0
# The status with which a check says that it could not tell this time, as
# when the network fails: sysexits.h's EX_TEMPFAIL.
UNDECIDED = 75
# GitHub sends no payload larger than 25 MB, and the headers with it are a
# few kilobytes.
LONGEST_DELIVERY = 32 * 1024 * 1024
# Linux names the idle time before the first keepalive probe TCP_KEEPIDLE;
# macOS names it TCP_KEEPALIVE, option 0x10, which Python names only from
# 3.10 on.
KEEPALIVE_IDLE = getattr(socket, "TCP_KEEPIDLE", getattr(socket, "TCP_KEEPALIVE", 0x10))


def address(text):
    """Returns the host and port that HOST:PORT names, or exits with
    status 1 if it names none."""
    host, _, port = text.rpartition(":")
    try:
        if host.startswith("[") and host.endswith("]"):
            host = host[1:-1]
            ipaddress.IPv6Address(host)
        # Connecting encodes a name this way, which fails for a name with a
        # label that is empty or over 63 characters long.
        elif not re.fullmatch(rb"[A-Za-z0-9_-]+(\.[A-Za-z0-9_-]+)*\.?", host.encode("idna")):
            raise ValueError
        if not re.fullmatch(r"[0-9]+", port) or not 0 < int(port) < 65536:
            raise ValueError
    except ValueError:
        sys.exit(f"webhook-relay-wait: {text} is not a valid HOST:PORT address")
    return host, int(port)


def filters(arguments):
    """Returns the path and value of each PATH=VALUE argument, or exits
    with status 1 if one is not of that form."""
    result = []
    for argument in arguments:
        path, equals, value = argument.partition("=")
        keys = path.split(".")
        if not equals:
            sys.exit(f"webhook-relay-wait: {argument!r} is not PATH=VALUE\n{USAGE}")
        if "" in keys:
            sys.exit(f"webhook-relay-wait: the path {path!r} has an empty key\n{USAGE}")
        result.append((keys, value))
    return result


def connect(host, port):
    """Returns a TLS 1.3 connection to the relay, whose certificate the
    system's certificate authorities vouch for, or exits with status 1 if
    the relay does not complete such a handshake, since trying again would
    not change that."""
    connection = socket.create_connection((host, port))
    # The relay sends nothing between deliveries, so a connection that died
    # without closing, as one does while the computer sleeps, is noticed
    # only by the kernel's probes: within about a minute and a half.
    connection.setsockopt(socket.SOL_SOCKET, socket.SO_KEEPALIVE, 1)
    connection.setsockopt(socket.IPPROTO_TCP, KEEPALIVE_IDLE, 30)
    connection.setsockopt(socket.IPPROTO_TCP, socket.TCP_KEEPINTVL, 10)
    connection.setsockopt(socket.IPPROTO_TCP, socket.TCP_KEEPCNT, 6)
    context = ssl.create_default_context()
    context.minimum_version = ssl.TLSVersion.TLSv1_3
    try:
        # A certificate names a host without the dot that ends a fully
        # qualified name.
        return context.wrap_socket(connection, server_hostname=host.removesuffix("."))
    except ssl.SSLEOFError:
        # The relay closed the connection, as it does while it restarts.
        raise
    except ssl.SSLError as error:
        sys.exit(f"webhook-relay-wait: {host}:{port} did not complete a TLS 1.3 "
                 f"handshake as a webhook relay: {error}")


def delivery(stream, relay):
    """Returns the next HTTP request that the relay passes on, or None if
    the stream ended between deliveries."""
    prefix = stream.read(4)
    if not prefix:
        return None
    if len(prefix) == 4:
        length = int.from_bytes(prefix, "big")
        if length > LONGEST_DELIVERY:
            sys.exit(f"webhook-relay-wait: {relay} sent a length of {length} bytes, "
                     f"which no delivery has, so it is not a webhook relay")
        request = stream.read(length)
        if len(request) == length:
            return request
    raise ConnectionError("the relay ended the stream partway through a delivery")


def parse(request):
    """Returns a delivery's event name, delivery ID, payload, and payload as
    the JSON text GitHub sent, or four Nones if the request does not hold
    a JSON payload as GitHub sends one."""
    stream = io.BytesIO(request)
    stream.readline()
    try:
        headers = http.client.parse_headers(stream)
        body = stream.read()
        if headers.get_content_type() == "application/x-www-form-urlencoded":
            body = urllib.parse.parse_qs(body.decode(), strict_parsing=True)["payload"][0].encode()
        # Numbers stay as the text GitHub wrote them in.
        payload = json.loads(body, parse_int=str, parse_float=str)
    except (http.client.HTTPException, ValueError, KeyError, RecursionError):
        return None, None, None, None
    return headers.get("X-GitHub-Event"), headers.get("X-GitHub-Delivery", ""), payload, body


def text(payload, keys):
    """Returns the string, number, true, false or null at a path in a
    payload, as text, or None if there is none."""
    value = payload
    for key in keys:
        if isinstance(value, dict) and key in value:
            value = value[key]
        elif (isinstance(value, list) and re.fullmatch(r"0|[1-9][0-9]{0,17}", key)
              and int(key) < len(value)):
            value = value[int(key)]
        else:
            return None
    if isinstance(value, str):
        return value
    return json.dumps(value) if isinstance(value, bool) or value is None else None


def pause(problem, action, delay):
    """Says what went wrong and what happens next, waits, and returns the
    delay to use if it goes wrong again."""
    print(f"webhook-relay-wait: {problem}; {action} in {delay:g}s",
          file=sys.stderr, flush=True)
    time.sleep(delay)
    return min(delay * 2, MAXIMUM_DELAY)


def met(check, body=b""):
    """Runs the check with a payload's JSON text as its input, until it
    can tell, and returns whether it says the condition is met, or exits
    with status 1 if it fails. Deliveries wait in the connection to the
    relay meanwhile."""
    delay = FIRST_DELAY
    while True:
        try:
            status = subprocess.run(check, input=body, stdout=sys.stderr).returncode
        except OSError as error:
            sys.exit(f"webhook-relay-wait: cannot run the check: {error}")
        if status != UNDECIDED:
            break
        delay = pause(f"the check could not tell (status {UNDECIDED})", "running it again",
                      delay)
    if status < 0:
        sys.exit(f"webhook-relay-wait: the check was ended by signal {-status}")
    if status > 1:
        sys.exit(f"webhook-relay-wait: the check exited with status {status}")
    return status == 0


def wait(relay, event, wanted, check):
    """Follows the relay until a delivery of the event matches every
    wanted path and value and the check, if any, is met. Returns the
    delivery's ID, or None if the check was met straight after
    connecting."""
    host, port = address(relay)
    delay = FIRST_DELAY
    while True:
        try:
            with connect(host, port) as connection, connection.makefile("rb") as stream:
                # Deliveries that the relay sends while the check runs wait
                # in the connection.
                if check and met(check):
                    return None
                while (request := delivery(stream, relay)) is not None:
                    # The relay is passing deliveries on, so it is working.
                    delay = FIRST_DELAY
                    name, found, payload, body = parse(request)
                    if (name == event
                            and all(text(payload, keys) == value for keys, value in wanted)
                            and (not check or met(check, body))):
                        return found
            problem = "the relay ended the stream"
        except OSError as error:
            problem = str(error) or type(error).__name__
        delay = pause(problem, "connecting again", delay)


def main():
    arguments, check = sys.argv[1:], []
    if "--" in arguments:
        split = arguments.index("--")
        arguments, check = arguments[:split], arguments[split + 1:]
        if not check:
            sys.exit(f"webhook-relay-wait: no check command follows --\n{USAGE}")
    if len(arguments) < 2:
        sys.exit(USAGE)
    if not ssl.HAS_TLSv1_3:
        sys.exit(f"webhook-relay-wait: this Python's TLS library, {ssl.OPENSSL_VERSION}, "
                 "has no TLS 1.3")
    wanted = filters(arguments[2:])
    sys.stdout.reconfigure(errors="backslashreplace")
    found = wait(arguments[0], arguments[1], wanted, check)
    if found is not None:
        print(found, flush=True)


if __name__ == "__main__":
    main()
