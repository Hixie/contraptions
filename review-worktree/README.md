# review-worktree

`review-worktree` installs a macOS URL handler (`ReviewWorktree.app`) for the `review-worktree:` URL scheme alongside a command-line executable at `~/.local/bin/review-worktree`. The application bundle runs in the background without a Dock icon or menu bar.

Opening a `review-worktree:CE` URL through macOS Launch Services passes the URL to `ReviewWorktree.app`. In Antigravity, the `review-worktree` plugin intercepts `[CE](review-worktree:CE)` clicks and runs `~/.local/bin/review-worktree` so Antigravity does not show an external-link confirmation dialog.

A worktree identifier such as `CE`, `ℂW2`, `ωW3`, or `INFRA2` names one local git checkout directory under `~/dev/`. The launcher maps that identifier to its directory. It then counts commits on the branch and checks open pull requests in `~/.cache/github-prs.tsv` (maintained by `github-hookbar` in this repository). Using those results, it opens an iTerm2 window matching the position and size of the frontmost iTerm2 window.

## Accepted identifiers

In the table below, `XX` is a one- or two-character base-36 worktree code (`0`–`9` and `A`–`Z`). URLs take the form `review-worktree:TARGET` or `review-worktree:///TARGET`.

| Identifier | Directory or meaning |
| --- | --- |
| `XX` | `~/dev/commonfabric/labs/XX` |
| `ℂXX` or `cXX` | `~/dev/commonfabric/cfs/XX` (`ℂ` alone names `cfs/root`) |
| `ωXX` or `wXX` | `~/dev/commonfabric/weaver/XX` (`ω` alone names `weaver/root`) |
| `INFRAXX` or `INFRA-XX` | `~/dev/commonfabric/infra/XX` (`INFRA` alone names `infra/root`) |
| `REPO-XX` | `~/dev/commonfabric/REPO/XX` (`web` is an alias for `web-weaver`) |
| `REPO` | `~/dev/commonfabric/REPO/root` |
| `denoXX` or `deno-XX` | `~/dev/denoland/XX` (`deno` alone names `denoland/root`) |
| `cliffyXX` or `cliffy-XX` | `~/dev/cliffy/XX` (`cliffy` alone names `cliffy/root`) |
| `contraptions`, `settings`, `usable-git` | `~/dev/NAME` |
| `dogfood`, `fishfood` | `~/dev/commonfabric/NAME` |
| `top/NNNN` | Issue `top/NNNN` on the team's issue tracker (`topics` in `labs`) |

## Commands typed into iTerm2

The launcher counts commits reachable from `HEAD` that are not reachable from `refs/remotes/upstream/main`. When the checkout has no `upstream` remote, it compares against `refs/remotes/origin/main` instead. Setting the `MAIN` environment variable replaces `main` with another branch name.

`l` is the shell helper from `~/bin/l` that changes to a checkout and prints its commit log and open pull requests. `c` is the diff helper from `usable-git` that displays commit diffs in `hixide` (the terminal pager in this repository).

| Open pull request in `~/.cache/github-prs.tsv` | Commits ahead of main | Command typed into iTerm2 | Window behavior |
| --- | --- | --- | --- |
| any (or a directory without `.git`, such as `dogfood`) | `0` | `cd -- WORKTREE && l` | stays open at the shell prompt |
| none | `1` or more | `cd -- WORKTREE && c --separate` | closes when `c` exits `0` |
| listed | `1` | `cd -- WORKTREE && c` | closes when `c` exits `0` |
| listed | `2` or more | `cd -- WORKTREE && c --separate` | closes when `c` exits `0` |

A `review-worktree:top/NNNN` link runs `l top/NNNN` in a window that closes when `l` exits `0`. When a URL opened through `ReviewWorktree.app` fails to resolve or its checkout directory is missing, `ReviewWorktree.app` opens an iTerm2 window that prints the error message on standard error and stays at the shell prompt. When run from the command line, `review-worktree` prints the error message on standard error and exits non-zero.

Commands that close on exit `0` run as `unset HISTFILE && COMMAND && exit` after a Ctrl-U character. Ctrl-U clears any keystrokes typed while the window was opening. Unsetting `HISTFILE` prevents `exit` from being written to shell history.

## Building, testing, and installing

```sh
make test
make install
```

`make test` builds `./review-worktree` and `./review-worktree-tests` without creating an application bundle in the working directory. `make install` assembles and signs `~/Applications/ReviewWorktree.app`. It then registers `review-worktree:` with macOS Launch Services via `lsregister` and links `~/.local/bin/review-worktree` to the installed executable.

From a terminal, `review-worktree TARGET ...` opens each target in iTerm2. Passing `--print-command` prints the shell command without opening iTerm2.
