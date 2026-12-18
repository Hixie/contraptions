#!/usr/bin/env python3
"""Waits until gcloud's credentials work, then exits.

Run it with --help to learn what it writes, when it returns, and with
which exit status.
"""

import ctypes
import http.client
import os
import pathlib
import select
import signal
import subprocess
import sys
import urllib.error
import urllib.request

USAGE = "usage: gcloud-auth-wait.py [--check | -h | --help]"
NOT_WORKING = "gcloud-auth-wait: {} do not work"
WAITING = NOT_WORKING + "; waiting for a login or a network change"
UNUSABLE = (NOT_WORKING + ", and Google's token server cannot be used: {}; "
            "waiting for a login or a network change")
CANNOT_RUN = "gcloud-auth-wait: cannot run gcloud: {}"
CANNOT_WATCH = "gcloud-auth-wait: cannot watch the network configuration"
TOO_OLD = "gcloud-auth-wait: needs Python 3.10 or later"
LOGIN_NEEDED = 3
HELP = f"""{USAGE}

Waits until gcloud can get an access token with both gcloud's own
credentials and the application default credentials, then exits with
status 0. Given --check, it also exits, with status {LOGIN_NEEDED}, once a login
is most likely needed. It writes nothing to standard output except this
help. To stop it, send it SIGTERM.

To ask someone to log in if and only if they need to, and then wait
until they have:

  1. Run it with --check, in the background if you cannot wait for
     the network to come back.
  2. If that exits with status 0, carry on: nobody needs to log in.
  3. If it exits with status {LOGIN_NEEDED}, start it without arguments in the
     background, then ask for a login. That run exits with status 0
     once the login works, even if the login came before it started.
  4. If either run exits with any other status, it could not check:
     report the line it wrote to standard error.

`gcloud auth login --update-adc` fixes both kinds of credentials. When
$GOOGLE_APPLICATION_CREDENTIALS names a file, no login fixes the
application default credentials: only changing that file does.

gcloud's own error output passes through to standard error. In the
lines quoted below, KINDS names the credentials that failed: "gcloud's
own credentials", "the application default credentials", or both,
joined by " and ".

Without arguments, if either token fails, it writes this line to
standard error, waits for a login or a network change, and checks
again, so the line can repeat:

{WAITING.format("KINDS")}

Given --check, if either token fails and a login is most likely
needed, it writes this line to standard error and exits with status {LOGIN_NEEDED}:

{NOT_WORKING.format("KINDS")}

Given --check, if either token fails but it cannot tell whether a login
would help, because Google's token server cannot be used, it writes
this line to standard error, where REASON says why, waits for a login
or a network change, and checks again, so the line can repeat:

{UNUSABLE.format("KINDS", "REASON")}

It has no timeout: it can wait forever.

It exits with status 1, writing one line to standard error:

  On Python older than 3.10:
{TOO_OLD}
  Given any other arguments:
{USAGE}
  When it cannot watch the network configuration:
{CANNOT_WATCH}
  When it cannot run gcloud, where REASON says why:
{CANNOT_RUN.format("REASON")}

Any other error ends it with a Python traceback on standard error and
status 1. Given only -h or --help, it prints this help and exits with
status 0. The README.md beside this script, in the contraptions
repository, describes how it works.
"""
TOKEN_SERVER = "https://oauth2.googleapis.com/"
NETWORK_CHANGE = "com.apple.system.config.network_change"
CHANGES = select.KQ_NOTE_WRITE | select.KQ_NOTE_DELETE | select.KQ_NOTE_RENAME
KINDS = {
    "gcloud's own credentials": [],
    "the application default credentials": ["application-default"],
}


def watch(queue, path):
    """Asks the queue to report the next change to the file at path, or,
    while it does not exist, to the nearest directory above it that does.
    Returns the open file descriptor."""
    descriptor = None
    # Each directory is watched before its child is looked for, so a
    # child created in between is still reported.
    for prefix in [*reversed(path.parents), path]:
        try:
            child = os.open(prefix, os.O_EVTONLY)
        except FileNotFoundError:
            break
        queue.control([select.kevent(child, select.KQ_FILTER_VNODE,
                                     select.KQ_EV_ADD, CHANGES)], 0)
        if descriptor is not None:
            os.close(descriptor)
        descriptor = child
    return descriptor


def watch_network(queue):
    """Asks the queue to report each change to the network configuration.
    Returns the file descriptor to which the system writes each one."""
    descriptor, token = ctypes.c_int(), ctypes.c_int()
    if ctypes.CDLL(None).notify_register_file_descriptor(
            NETWORK_CHANGE.encode(), ctypes.byref(descriptor), 0, ctypes.byref(token)):
        sys.exit(CANNOT_WATCH)
    os.set_blocking(descriptor.value, False)
    queue.control([select.kevent(descriptor.value, select.KQ_FILTER_READ)], 0)
    return descriptor.value


def works(kind):
    """Returns whether gcloud can get an access token with the given kind
    of credentials."""
    try:
        result = subprocess.run(["gcloud", "auth", *KINDS[kind], "print-access-token"],
                                stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL)
    except OSError as error:
        sys.exit(CANNOT_RUN.format(error.strerror))
    return result.returncode == 0


def failing():
    """Returns the kinds of credentials with which gcloud cannot get an
    access token, joined with "and", or an empty string."""
    return " and ".join(kind for kind in KINDS if not works(kind))


def server_problem():
    """Returns why Google's token server cannot be used, or None if it
    answers without a server error."""
    try:
        urllib.request.urlopen(TOKEN_SERVER).close()
    except urllib.error.HTTPError as error:
        return f"it answered with status {error.code}" if error.code >= 500 else None
    except urllib.error.URLError as error:
        return str(error.reason)
    except http.client.HTTPException:
        return "it did not answer in HTTP"
    except OSError as error:
        return str(error)
    return None


def main():
    if signal.getsignal(signal.SIGINT) is signal.default_int_handler:
        signal.signal(signal.SIGINT, signal.SIG_DFL)
    arguments = sys.argv[1:]
    if arguments in (["--help"], ["-h"]):
        print(HELP, end="")
        return
    if sys.version_info < (3, 10):
        sys.exit(TOO_OLD)
    if arguments not in ([], ["--check"]):
        sys.exit(USAGE)
    check = arguments == ["--check"]
    config = pathlib.Path(os.environ.get("CLOUDSDK_CONFIG")
                          or pathlib.Path.home() / ".config" / "gcloud").absolute()
    activator = config / "active_config"
    default = pathlib.Path(os.environ.get("GOOGLE_APPLICATION_CREDENTIALS")
                           or config / "application_default_credentials.json").absolute()
    queue = select.kqueue()
    network = watch_network(queue)
    while True:
        # The watches start before the files are read and before the
        # check, so a change during either still wakes the script.
        descriptors = [watch(queue, activator)]
        try:
            active = activator.read_text()
        except FileNotFoundError:
            active = ""
        name = os.environ.get("CLOUDSDK_ACTIVE_CONFIG_NAME") or active or "default"
        descriptors += [watch(queue, path) for path in [
            config / "credentials.db", default, config / "configurations" / f"config_{name}"]]
        kinds = failing()
        if not kinds:
            return
        problem = check and server_problem()
        if not check:
            print(WAITING.format(kinds), file=sys.stderr, flush=True)
            queue.control(None, 1)
        elif problem:
            print(UNUSABLE.format(kinds, problem), file=sys.stderr, flush=True)
            queue.control(None, 1)
        # A change that came during the check makes its result stale.
        elif not queue.control(None, 1, 0):
            print(NOT_WORKING.format(kinds), file=sys.stderr)
            sys.exit(LOGIN_NEEDED)
        for descriptor in descriptors:
            os.close(descriptor)
        try:
            os.read(network, 4096)
        except BlockingIOError:
            pass


if __name__ == "__main__":
    main()
