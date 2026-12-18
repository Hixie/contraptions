# webhook-relay-wait

Waits until a GitHub webhook relay passes on a delivery that matches a
filter, then prints the delivery's ID and exits. Given a check command,
it waits instead until the check says that some condition is met,
running the check once when it connects and again after each matching
delivery.

It lets an agent sleep until something happens on GitHub without asking
GitHub over and over. For example, this waits for the next push to the
main branch of `OWNER/REPO`:

```
webhook-relay-wait.py relay.example:443 push repository.full_name=OWNER/REPO ref=refs/heads/main
```

A webhook relay is a service that receives GitHub's webhook deliveries
and passes each one on, unchanged, to every client connected to it over
TLS. [The relay protocol](#the-relay-protocol) describes it. For
streams of server-sent events, use event-stream-wait instead. The two
scripts pick values out of JSON with the same paths, exit with the same
statuses, and connect again in the same way.

## Usage

It needs Python 3.9 or later, built with OpenSSL 1.1.1 or later, which
offers TLS 1.3. The Python that comes with macOS, in `/usr/bin`, is built
with LibreSSL and does not, and the script says so and exits. With
OpenSSL 3.5 or later, the script also offers a key exchange that combines
X25519 with ML-KEM-768, which resists a quantum computer, and uses it
when the relay offers it too. The relay's certificate is checked against
the certificate authorities that Python's OpenSSL trusts; a Python from
python.org's macOS installer trusts none until its
`Install Certificates.command` has run.

```
webhook-relay-wait.py HOST:PORT EVENT [PATH=VALUE ...] [-- CHECK [ARGUMENT ...]]
```

HOST:PORT is the relay's address. An IPv6 address is written in
brackets, as in `[2001:db8::1]:443`. EVENT is the name of a webhook
event, such as `push`, `pull_request` or `workflow_run`, as GitHub gives
it in each delivery's `X-GitHub-Event` header. A delivery matches when
its event name is EVENT exactly and its payload has VALUE at every PATH.

PATH is a list of keys separated by dots. Each key names a member of an
object or, as a number counting from 0 written without leading zeros, an
element of an array. These are the same paths that event-stream-wait and
github-hookbar's event stream setting take. For example, given a payload
of

```json
{"number": 12, "pull_request": {"merged": true, "labels": [{"name": "bug"}]}}
```

the path `pull_request.labels.0.name` picks `bug`. A path cannot name a
key that contains a dot or an equals sign; everything after the first
equals sign in an argument is the value. A path with an empty key, such
as `pull_request..merged`, makes the script exit with a status of 1.

VALUE is compared exactly with what is at PATH: white space and case
count. A string matches its own text. A number matches its text as
written in the payload, so `number=12` matches the payload above, and
`true`, `false` and `null` match those words, so
`pull_request.merged=true` matches it too. A string that holds the same text matches as well. An
object or an array never matches. Neither does a path that leads
nowhere.

Without a check, the first matching delivery ends the wait. The script
prints the delivery's ID, from its `X-GitHub-Delivery` header, followed
by a line feed, to its standard output, and exits with status 0. A
delivery without that header, which GitHub never sends, prints an empty
line. Deliveries that GitHub sent before the script connected do not
count, because the relay keeps none, so a wait without a check reports
only what happens next. A delivery whose body is not JSON, or not a form
with JSON in its `payload` field, never matches.

## Checks

Some conditions cannot be decided from a delivery alone. "The deployed
commit is X or a later commit built on X" needs to know which commit
was deployed and how it relates to X, and a deployment may skip
commits. Some conditions may already be true when the wait starts.
Asking GitHub first and connecting afterwards would miss a delivery that
arrives in between, because the relay keeps no history.

A check command answers both. Everything after `--` is the command and
its arguments, run without a shell. The script runs it each time it
connects to the relay, once the connection is open, and again after each
matching delivery. Deliveries that the relay sends while the check runs
wait in the connection until the script reads them. The relay starts
sending them only once it accepts the connection, though, as [the relay
protocol](#the-relay-protocol) explains, and that can be a moment after
the check has started. The check's exit status says what to do:

- 0 means the condition is met. The script exits with status 0.
- 1 means the condition is not met yet. The script keeps waiting.
- 75, which `sysexits.h` names `EX_TEMPFAIL`, means the check could not
  tell this time, for example because the network failed. The script
  runs it again with the same input, after three seconds at first and
  doubling each time up to a minute, saying so on its standard error.
  Deliveries that arrive meanwhile wait in the connection. If the relay
  drops the connection meanwhile, the script connects again once the
  check can tell, and the check runs again after connecting, as always.
  A check should exit with 75 only when the failure will pass. A check
  that exits with 75 for a failure that lasts, such as a misspelt
  repository name, keeps the script waiting forever.
- Any other status means the check failed. The script writes the status
  to its standard error and exits with status 1, rather than waiting for
  something the check cannot see. So does a check that a signal ends or
  that cannot be run.

When the check is met straight after the script connects, the script
prints nothing. That means the condition was already true when the
script started, or, if the script had to connect again, that it became
true while the script was not connected. When the check is met after a
delivery, the script prints that delivery's ID. Both the check's
standard output and its standard error go to the script's standard
error, so the script's standard output holds only the ID.

After a delivery, the check reads the delivery's payload on its standard
input: the JSON text exactly as GitHub sent it, taken from the `payload`
field for a webhook that sends forms. After connecting, its standard
input is empty. A check should decide from the payload whenever it has
one, because GitHub's API can still show the old state for a while after
GitHub has sent the webhook. A check that asked the API instead could
answer "not yet", and the wait would go on until the next matching
delivery, however long that takes.

After connecting, the API is all a check has. A change made shortly
before the relay started sending deliveries to the script can therefore
be missed: the script never receives its delivery, and the API may not
show it yet. The relay keeps no history, so the script cannot close that
gap itself.

A check that asks GitHub costs a request each time it runs. Filter for
the deliveries that can change the answer, so the check runs only then.
The checks below make at most two requests per run, and none run on a
timer. They use `jq` to read the payload.

### Wait until a deployment includes a commit

Say that a workflow, `.github/workflows/deploy.yml`, deploys a commit,
and that each run's title is `Deploy` followed by the commit's full
SHA. This check, `deployed.sh`, is met once the newest successful run
deployed COMMIT or a later commit built on it. After a delivery, it
reads the deployed commit from the run in the payload, and a run with
any other title is not yet an answer. After connecting, it asks for the
newest successful run with such a title. When GitHub refuses a request
with a 4xx status other than for a rate limit, or `gh` cannot run, it
fails; when a request fails any other way, such as for want of a network
or because of a rate limit, it exits with 75:

```sh
#!/bin/sh
# Usage: deployed.sh OWNER/REPO WORKFLOW COMMIT
repository=$1 workflow=$2 wanted=$3
errors=$(mktemp) || exit 2
trap 'rm -f "$errors"' EXIT
api() {
  gh api "$@" 2>"$errors" && return
  failed=$?
  cat "$errors" >&2
  [ "$failed" -eq 1 ] || exit 2
  grep -q -i -e 'rate limit' -e '(HTTP 429)' "$errors" && exit 75
  grep -q '(HTTP 4[0-9][0-9])' "$errors" && exit 2
  exit 75
}
title='capture("^Deploy (?<sha>[0-9a-f]{40})$").sha'
payload=$(cat)
if [ -n "$payload" ]; then
  deployed=$(printf '%s' "$payload" | jq -r ".workflow_run.display_title | $title") || exit 2
  [ -n "$deployed" ] || exit 1
else
  deployed=$(api "repos/$repository/actions/workflows/$workflow/runs?status=success&per_page=30" \
    --jq "[.workflow_runs[].display_title | $title][0] // empty") || exit
  [ -n "$deployed" ] || exit 2
fi
status=$(api "repos/$repository/compare/$wanted...$deployed" --jq .status) || exit
case $status in
  ahead|identical) exit 0 ;;
  behind|diverged) exit 1 ;;
  *) exit 2 ;;
esac
```

GitHub's compare API says `ahead` or `identical` when the deployed
commit contains COMMIT, and `behind` or `diverged` when it does not.
Anything else, such as a commit GitHub does not know, makes the check
fail. Only a completed, successful run of the workflow can change the
answer, so that is the filter:

```
webhook-relay-wait.py relay.example:443 workflow_run action=completed \
    workflow_run.conclusion=success repository.full_name=OWNER/REPO \
    workflow_run.path=.github/workflows/deploy.yml \
    -- ./deployed.sh OWNER/REPO deploy.yml COMMIT
```

The branch and pull request checks below end the wait whenever they
fail, even when the network has only gone for a moment. A check that
should ride that out can tell its failures apart as `deployed.sh` does.

### Wait until a branch contains a commit

Only a push to the branch can change the answer. This check runs in a
clone of the repository, and COMMIT is a full SHA. After a delivery, it
fetches the commit that the push made the branch's tip, named by the
payload's `after` field; after connecting, it fetches the branch. It
fetches COMMIT too, so the clone need not have it already. Then `git
merge-base --is-ancestor` says whether the tip contains COMMIT. It exits
with 0, 1, or another status for an error, just as a check does:

```
webhook-relay-wait.py relay.example:443 push repository.full_name=OWNER/REPO \
    ref=refs/heads/BRANCH \
    -- sh -c 'tip=$(jq -r .after) || exit 2
              git fetch --quiet origin "${tip:-$1}" "$0" || exit 2
              git merge-base --is-ancestor "$0" FETCH_HEAD' COMMIT BRANCH
```

### Wait until a pull request is merged

Only closing the pull request can merge it. After a delivery, which the
filter makes a closing, the check reads the payload's `merged` field.
After connecting, it asks for the pull request. It fails if the pull
request was closed without being merged, since it will then not be
merged unless someone reopens it:

```
webhook-relay-wait.py relay.example:443 pull_request action=closed \
    repository.full_name=OWNER/REPO number=N \
    -- sh -c 'payload=$(cat)
              if [ -n "$payload" ]; then
                answer=$(printf "%s" "$payload" | jq "if .pull_request.merged then 0 else 2 end")
              else
                answer=$(gh api "repos/$0/pulls/$1" \
                  --jq "if .merged then 0 elif .closed_at then 2 else 1 end")
              fi || exit 2
              exit "$answer"' OWNER/REPO N
```

### Wait for the next event, with no check

Without a check, the wait ends at the first matching delivery after the
script connects. This waits for the next run of any workflow in
`OWNER/REPO` to fail:

```
webhook-relay-wait.py relay.example:443 workflow_run action=completed \
    workflow_run.conclusion=failure repository.full_name=OWNER/REPO
```

## Connections

When the connection ends or cannot be made, the script connects again
after three seconds. Each failure in a row doubles the delay, up to a
minute. A connection that cannot be made is a failure, and so is one
that ends before the relay passes on a whole delivery. Each time, the
script writes a line to its standard error saying why and how long it
will wait. A relay that cannot be reached keeps the script waiting until
it can be.

The relay keeps nothing for a client that is not connected, so
deliveries that arrive between connections are lost. A check runs again
after each new connection, so a condition that became true in between is
still noticed, unless GitHub's API does not show it yet when the check
runs. A wait without a check misses a matching delivery that arrives in
between.

The relay sends nothing between deliveries, so the script turns on TCP
keepalive. A connection that dies without closing, for example while
the computer sleeps, is noticed within about a minute and a half.

A relay that closes the connection during the TLS handshake, as one does
while it restarts, is connected to again in the same way.

A frame longer than 32 MiB, which no delivery is, means that the address
is not a webhook relay. The script then writes the reason to its
standard error and exits with status 1. So does a relay that does not
complete a TLS 1.3 handshake with a certificate that the trusted
certificate authorities vouch for, for the name or address given: a
relay that speaks no TLS, a relay with the wrong certificate, or a relay
that offers only older versions of TLS. So does an argument that is not
of the right form, such as an address without a port; the script checks
its arguments before it connects. A plain TCP port that sends deliveries
shows up as such when the first delivery arrives, since the script's
handshake gets no other answer.

## The relay protocol

This section describes what a webhook relay does, in enough detail to
write a relay or a client that works with this script.

- **Connecting.** A client opens a TLS 1.3 connection to the relay's
  port, and checks the relay's certificate as a web browser would. There
  is no HTTP and no request: connecting is subscribing. The client need
  send nothing after the handshake, and the relay ignores anything it
  does send. The relay subscribes a client when the handshake completes,
  which can be shortly after the client's own call to connect has
  returned. A delivery that arrives in between is not sent to that
  client.
- **Frames.** Each delivery arrives as a frame: the length of the
  request in bytes, as a 4-byte big-endian unsigned integer, followed by
  that many bytes holding the HTTP request exactly as GitHub sent it to
  the relay. That is the request line, the header lines, a blank line
  and the body. The next frame starts straight after. The relay sends
  nothing but frames. A frame counts only once all of it has arrived.
  When a stream ends partway through a frame, the fragment is not a
  delivery.
- **Headers.** The event name is in the `X-GitHub-Event` header, and the
  delivery ID is in `X-GitHub-Delivery`. Header names may differ in case
  from what GitHub sent. A load balancer in front of the relay may add
  headers, such as `Via` and `X-Forwarded-For`.
- **Signatures.** GitHub signs each body with the webhook's secret and
  puts the signature in the `X-Hub-Signature-256` header. A relay passes
  on only deliveries whose signature it has checked against the secret,
  so that nobody else can make it send a delivery. The signature covers
  only the body. The headers, `X-GitHub-Event` among them, are not
  signed.
- **Body.** The body is exactly what GitHub signed, so a client that
  knows the webhook's secret can check the signature again. It is
  usually JSON, with a content type of `application/json`. A
  webhook can instead be set to send
  `application/x-www-form-urlencoded`, in which case the JSON is in the
  form's `payload` field.
- **Order and loss.** Every subscriber receives deliveries in the same
  order. There is no history and no replay: a client never receives a
  delivery that arrived while it was not connected. The relay drops a
  subscriber that falls too far behind, and the stream ends without
  warning when the relay restarts. Connecting again is the client's job.
  GitHub can deliver the same event again when asked to, so a delivery
  can arrive more than once.
- **Silence.** The relay sends nothing between deliveries. Reading alone
  cannot tell a dead connection from a quiet one, so a client needs TCP
  keepalive to notice a connection that died without closing. Linux and
  macOS send the first probe only after two hours of quiet unless told
  otherwise, so a client should set a shorter idle time.
- **Access.** Access control, if any, is whatever network can reach the
  port. Anyone who can connect receives every delivery. TLS keeps the
  deliveries from the networks in between, not from other subscribers.

## Tests

```
python3 -m unittest test_webhook_relay_wait
```

The tests run the script against a local fake relay that answers each
connection with a scripted stream of frames, over TLS with a certificate
from a certificate authority the tests make. They need the `openssl`
command of OpenSSL 3.0 or later, which makes it, and `lsof`, which
checks run by two of the tests use to see which connections the script
holds. A few tests wait for the script's delays between connections, so
the tests take about 35 seconds.
