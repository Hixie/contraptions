# gcloud-auth-wait

Waits until the Google Cloud command-line tool, gcloud, has credentials
that work, then exits.

It lets an agent that needs Google Cloud sleep until someone logs in,
without asking over and over. It runs only on macOS, and needs Python
3.10 or later.

## Usage

```
gcloud-auth-wait.py [--check | -h | --help]
```

`gcloud-auth-wait.py --help` prints what an agent needs to use the
script. It gives the steps an agent follows to ask someone to log in
only when a login is needed, and then wait until they have. For each
outcome, it gives the line the script writes of its own, when it
returns, and its exit status. This README explains the reasons behind
that behaviour, and the details an agent does not need.

The script asks gcloud for an access token twice: once with gcloud's own
credentials, and once with the application default credentials, which
client libraries and tools such as OpenTofu use. If both work, it exits
with status 0.

If either fails, the script waits for a change to gcloud's credential
or configuration files, or to the network configuration, and then asks
gcloud again.

Given `--check`, the script also has to say whether to ask for a login,
and gcloud cannot tell it: gcloud says to log in even when it cannot
reach Google's token server. So the script asks that server whether it
answers. When it does not, or answers with a server error, the script
cannot tell whether a login would help, so it waits as above. When the
server answers, a login is most likely needed, and the script exits
with status 3, so that an agent can ask for one. Statuses 1 and 2 are
left to errors, since Python exits with status 2 when it cannot open a
script.

Errors on Google's side that the token server does not show leave the
script waiting until the next change, since nothing reports when such a
problem ends.

The script asks the token server using Python's proxy settings, from
the environment or else from macOS, and Python's certificate store.
Those can differ from gcloud's own `proxy/*` and
`core/custom_ca_certs_file` settings, and then the script and gcloud
can disagree about whether the server answers.

If a change to gcloud's files or to the network configuration comes
while `--check` asks gcloud and the token server, the answers may be
stale, so the script checks again at once, writing nothing, instead of
exiting with status 3.

The script puts no time limit on gcloud or on its request to the token
server, so a stalled network can hold up a check indefinitely. Changes
that come meanwhile wait until the check ends.

`gcloud auth login --update-adc` fixes both kinds of credentials.
`gcloud auth login` fixes only gcloud's own, and
`gcloud auth application-default login` only the application default
credentials. No login changes a file that
`GOOGLE_APPLICATION_CREDENTIALS` names; only changing the file does.

The script checks the Python version before its arguments, except that
it prints its help on any version from 3.6, which its help's
formatting needs. It needs Python 3.10 for
`os.O_EVTONLY`. A signal that ends it, such as SIGINT or SIGTERM, ends
it as it ends any process, without a traceback, unless SIGINT was
ignored when it started, in which case it stays ignored.

## How it notices a login

gcloud keeps its own credentials in `credentials.db`, and the
application default credentials in
`application_default_credentials.json`. The active configuration says
which account's credentials gcloud uses. `active_config` names it,
unless the `CLOUDSDK_ACTIVE_CONFIG_NAME` environment variable does; if
neither does, it is `default`. Configuration `NAME` is kept in
`configurations/config_NAME`. All of
these are in gcloud's configuration directory, which is the one named
by the `CLOUDSDK_CONFIG` environment variable, or `~/.config/gcloud` if
it is not set. When the `GOOGLE_APPLICATION_CREDENTIALS` environment
variable names a file, gcloud reads the application default credentials
from that file instead, so the script watches that file.

The script asks the kernel to report the next change to any of these
files, using `kqueue`, and does no work until one arrives. It also asks
the system's notification service, `notifyd`, to report changes to the
network configuration. While a file does not exist, it watches the
nearest directory above it that does, instead. Asking gcloud for a
token that it cannot get changes none of these files. While the script
watches a directory, though, any change to the directory's entries
wakes it, and costs another check. For example, gcloud creates files
in its configuration directory the first time it runs, and adds and
removes one each time it saves a new access token.

The watches start before the script reads `active_config` and asks
gcloud for access tokens, so a change while it does either still wakes
it.

## Tests

```
python3 -m unittest test_gcloud_auth_wait
```

The tests run the script with its configuration directory in a
temporary directory, with a stand-in for gcloud that succeeds only for
the kinds of credentials each test names, with a notification of the
test's own in place of the network change notification, and with a
local server, or a port on which nothing listens, in place of Google's
token server.
