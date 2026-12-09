# event-stream-wait

Waits until a stream of server-sent events reports a value other than a
given one, then prints that value and exits.

It lets an agent sleep until something changes without asking over and
over. For example, Wikimedia publishes every change to its wikis as a
stream of events, each with a `type` such as `edit`, `new` or `log`. This
waits for the next change that is not an ordinary edit, and prints its
type:

```
event-stream-wait.py https://stream.wikimedia.org/v2/stream/recentchange type edit
```

## Usage

It needs Python 3.10 or later, for the TCP keepalive settings described
below.

```
event-stream-wait.py URL PATH VALUE
```

URL names a stream of server-sent events, the format that a web page's
`EventSource` reads. The script asks for it with `event-stream-wait` as
its user agent, since some servers refuse requests that name none. Each
event's data is read as JSON, and PATH picks a string out of it. PATH is
a list of keys separated by dots. Each key names a member of an object
or, as a number counting from 0 written without leading zeros, an
element of an array. For example, given an event whose data is

```json
{"message": {"text": "Back at 3pm", "tags": ["away", "lunch"]}}
```

the path `message.text` picks `Back at 3pm`, and `message.tags.1` picks
`lunch`. A path cannot name a key that contains a dot. A path with an
empty key, such as `message..text`, makes the script exit with a status
of 1. These are the same paths that github-hookbar's event stream setting
takes. Events whose data is not JSON, or that have no string at the path,
are ignored. So are the fields of an event other than `data` and
`retry`, such as its type and ID, so the script does not ask the server
to resume where an earlier connection left off.

When an event's string differs from VALUE, the script prints the string,
followed by a line feed, to its standard output, and exits with status 0.
The comparison is exact: white space counts. VALUE is taken as it is,
even when it starts with `-`. The first event after connecting counts
too, so a value that changed before the script started is reported
straight away. Characters that cannot be written as UTF-8, such as an
unpaired surrogate, are printed as backslash escapes.

## Connections

When the connection ends, cannot be made, or gets an answer with a 5xx
status, as a server can while it restarts, the script connects again. It
waits for the delay the server chose with the stream's `retry` field, or
three seconds if the server chose none, but never less than 10
milliseconds or more than a minute. A connection that ends before the
server sends an event counts as a failure, and each failure in a row
doubles the delay, up to a minute. Each time, it writes a line to its
standard error saying why and how long it will wait. It turns on TCP keepalive, so a connection that dies without
closing, for example while the computer sleeps, is noticed within about a
minute and a half. A server that cannot be reached keeps the script
waiting until it can be.

An answer with any other status than 200, including a redirect, or with a
content type other than `text/event-stream`, makes the script write the
reason to its standard error and exit with status 1. So does a server
whose certificate is not valid. So does a URL that is not a valid `http`
or `https` URL, or that has a user name or password, white space, control
characters, or characters outside ASCII in it; the script checks the URL
before it connects.

To wait for a GitHub webhook relay rather than a stream of server-sent
events, use webhook-relay-wait.

## Tests

```
python3 -m unittest test_event_stream_wait
```

The tests run the script against a local server that answers each
connection with a scripted response.
