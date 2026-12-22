# review-worktree

`review-worktree` installs a macOS URL handler (`ReviewWorktree.app`) for the `review-worktree:` URL scheme alongside a command-line executable at `~/.local/bin/review-worktree`. The application bundle runs in the background without a Dock icon or menu bar.

`review-worktree` passes each target name to an external executable at `~/.config/review-worktree/resolve` to learn which directory to use, which shell command to run, and whether to close the terminal window afterwards. It then opens a new iTerm2 window matching the position and size of the frontmost iTerm2 window.

## Resolver protocol

URLs take the form `review-worktree:TARGET`, `review-worktree:/TARGET`, or `review-worktree:///TARGET`, with an optional trailing `/` and optional `?query` or `#fragment`. `review-worktree` percent-decodes `TARGET` and rejects whitespace, control characters, byte-order marks (`U+FEFF`), empty slash-separated segments, and `.` or `..` segments. Bare `TARGET` arguments passed on the command line follow the same target rules when they do not contain `:` before `/`, `?`, or `#`.

For each target, `review-worktree` runs the resolver executable with `TARGET` as its single argument, `/` as its working directory, and `/dev/null` as standard input. `--resolver PATH` overrides `REVIEW_WORKTREE_RESOLVER`, and `REVIEW_WORKTREE_RESOLVER` overrides `~/.config/review-worktree/resolve`.

When resolution succeeds, the resolver exits with status `0` and writes three NUL-separated UTF-8 fields (`MODE\0DIRECTORY\0COMMAND`) to standard output with no trailing newline:

| Field | Accepted values | Meaning |
| --- | --- | --- |
| `MODE` | `keep` or `close` | `keep` leaves the iTerm2 window at its shell prompt; `close` exits the shell when `COMMAND` exits with status `0` |
| `DIRECTORY` | absolute directory path or empty | When non-empty, `review-worktree` runs `cd -- DIRECTORY && COMMAND`; when empty, it runs `COMMAND` without changing directory |
| `COMMAND` | single-line shell command | Command typed into the interactive shell (must contain at least one non-whitespace character and no control characters) |

For example, `~/.config/review-worktree/resolve` can map a target name to a checkout under `~/src` and run `git status`:

```sh
#!/bin/sh
dir="$HOME/src/$1"
if [ ! -d "$dir" ]; then
  printf '%s: folder does not exist (%s)\n' "$1" "$dir" >&2
  exit 1
fi
printf 'keep\0%s\0%s' "$dir" 'git status'
```

When the resolver exits non-zero, it writes its error message to standard error. From the command line, `review-worktree` prints that message on standard error and exits with the resolver's exit status. When `ReviewWorktree.app` opens a failing URL through macOS Launch Services, it opens an iTerm2 window that prints the error message on standard error and stays at the shell prompt.

## Commands typed into iTerm2

`review-worktree` types a Ctrl-U character before the command line to clear any keystrokes typed while the new iTerm2 window was opening. It quotes `DIRECTORY` as a single shell word. Simple commands made of plain `[A-Za-z0-9_./-]` words run directly, and all other commands run inside `eval -- ...`. Commands with `MODE` set to `close` run inside `unset HISTFILE && ... && exit` so `exit` is not saved to shell history.

## Building, testing, and installing

```sh
make test
make install
```

`make test` builds `./review-worktree` and `./review-worktree-tests` without creating an application bundle in the working directory. It then runs `./review-worktree-tests`. `make install` assembles and signs `~/Applications/ReviewWorktree.app`. It then registers `review-worktree:` with macOS Launch Services via `lsregister` and links `~/.local/bin/review-worktree` to the installed executable.

From a terminal, `review-worktree TARGET ...` opens each target in iTerm2. Passing `--print-command` prints the shell command without opening iTerm2.
