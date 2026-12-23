# claude-account-switch

## TL;DR

Run the commands from this directory.

The first time you switch:

1. Signed in to the account whose sidebar has your sessions, run
   `./account-switch.sh record`.
2. In the app, sign out, sign in to another account, and wait for the
   app to finish opening.  Do not start any work.
3. Quit the app completely (⌘Q).
4. Run `./account-switch.sh move`.
5. Open the app.
6. File any sessions `move` lists into sidebar groups, and make any
   sidebar setting it lists, or ask Claude in a Code session to follow
   what `./account-switch.sh for-claude` prints.

Every time after that, to any account:

1. In the app, sign out, sign in to another account, and wait for the
   app to finish opening.  Do not start any work.
2. Quit the app completely (⌘Q).
3. Run `./account-switch.sh move`.
4. Open the app.
5. File any sessions `move` lists into sidebar groups, and make any
   sidebar setting it lists, or ask Claude in a Code session to follow
   what `./account-switch.sh for-claude` prints.

If you ever switched with the old `link` command, do this once first:

1. Quit the app completely (⌘Q).
2. Run `./account-switch.sh move`.
3. Run `./account-switch.sh recover --apply`.
4. Open the app.

## About

Carries the Claude desktop app's session list from one Claude account to
another, so that signing out of one account and into a second one does not
leave you looking at an empty sidebar.

Everything this script touches is a local file under your home directory.
It moves one on-disk index between accounts you are already entitled
to use.  It has nothing to do with billing, rate limits, or how either
account is authenticated.

## The problem it solves

The Claude desktop app keeps two quite different things on disk, and only
one of them is tied to the account you are signed in as.

The conversation history is not tied to your account at all.  Every turn
of every session is one line of JSON in a file named after the session:

```
~/.claude/projects/<working-directory-name>/<session-id>.jsonl
```

Nothing in those paths or those files identifies an account.  Signing out
and back in as somebody else does not touch them.

The list of sessions the app shows you in the sidebar is tied to your
account.  The app writes one file per session, holding the title, the
star, the working directory, the model, the effort level, the permission
mode, any linked pull requests and the set of enabled tools, into a
directory named after your account identifier and your organization
identifier:

```
~/Library/Application Support/Claude/claude-code-sessions/<account>/<org>/
~/Library/Application Support/Claude/local-agent-mode-sessions/<account>/<org>/
```

Signing in as a second account makes the app work out a different
directory name, find nothing there, and show you an empty sidebar.  The
transcripts are all still on disk; what is missing is the index that
points at them.

Neither identifier appears anywhere inside the session files themselves.
This was checked by searching every file in a directory of 1084 of them,
and neither the account identifier nor the organization identifier
occurred in any of them.  Only the directory name carries that
information.  So the whole list can be handed to the second account by
moving the first account's directory to the second account's directory
name.  Within one disk, that move is a rename, however large the list is.

The directory has to be moved, not linked.  The app opens its session
directory with `O_DIRECTORY | O_NOFOLLOW`, which refuses a symbolic link,
so when the directory is a link every save fails:

```
Failed to save session local_<id>: ENOTDIR: not a directory, open '.../claude-code-sessions/<account>/<org>'
```

The app still reads the list through a link, so the sidebar looks right,
but every change stays in memory.  An earlier version of this script
linked the directories, and every session started under the second
account was gone from the sidebar once the app quit.  The transcripts
were intact.  `recover`, described below, rebuilds the lost entries.

## Running it

```bash
./account-switch.sh status    # who is recorded, who is signed in
./account-switch.sh record    # once, signed in as the account holding the list
./account-switch.sh move      # after each switch to another account
./account-switch.sh groups    # what each account has filed in sidebar groups
./account-switch.sh layout    # how each account lays out the sidebar
./account-switch.sh for-claude  # steps for Claude to copy the sidebar over
```

The whole procedure:

1. Run `record` once, while signed in as the account whose sidebar has
   your sessions.  It writes the account and organization identifiers to
   `~/.claude-account-switch-state`, which is the only state the script
   keeps.  That file stays in your home directory and is not part of this
   repository, because it names your accounts.
2. Sign out in the app, sign in as another account, and let the app
   finish opening.  It needs to have opened at least once as that
   account, because `move` finds the organization identifier by looking
   at the directory the app creates when it signs in.  Do not start work
   yet: the sidebar is empty until `move` has run.  (If the old `link`
   command linked this account's directory, the sidebar shows the list
   but nothing you do is saved; see the last list in the TL;DR.)
3. Quit the app completely.  `move` refuses to run while the app is
   running, because it moves files the app writes to as it goes.
4. Run `move`.  It moves the list into the signed-in account's directory
   and records that account as the one holding the list.
5. Open the app again.  The full session list is there.

To switch again, to this account or any other, repeat steps 2 to 5.
`record` is not needed again.  The script records which account holds
the list, so this works with any number of accounts.

`status` is safe to run at any time and changes nothing.  It prints the
recorded account and the signed-in account side by side, with the entry
count for each directory, and lists every symbolic link left by the
earlier version of this script.  Running it is the quickest way to see whether a
switch has actually taken effect.

`move` is idempotent.  Run a second time it reports that the list is
already with the signed-in account and does nothing else.

## Which file says who you are signed in as

`~/.claude.json` is the wrong place to look, and this is the single most
misleading thing about the layout.

Its `oauthAccount` block looks authoritative — it holds an account
identifier, an organization identifier, an email address and a display
name — but it is a cached copy of the account profile, rewritten only
when something successfully fetches the profile afresh.  After a switch
it goes on naming the previous account, for a long time.  It was observed
still naming the first account while the app had been signed in as the
second account for over half an hour, with other parts of that same file
being rewritten throughout, so the file as a whole is live; it is the
`oauthAccount` block alone that lags.  Taking the account from that block
after a switch therefore hands back the account you have just left, and
the failure is silent: a comparison against it reports that nothing has
changed, rather than reporting an error.

Two places do track the account that is actually signed in.  The app's own
configuration file,
`~/Library/Application Support/Claude/config.json`, holds it under the key
`lastKnownAccountUuid`.  The app also creates the `<account>/<org>`
directory at the moment it signs in, so the newest such directory under an
account is the organization now in use.  The script uses both of these,
and reads `~/.claude.json` only to put an email address next to an
identifier when it prints one.  When that cached snapshot is about some
other account, it prints `unknown` rather than a name that would be wrong.

## What `move` does with files the signed-in account already wrote

By the time `move` runs, the signed-in account has normally written a file
or two of its own, such as `scheduled-tasks.json`, which the app creates
at startup.  If it has been used on this machine before, it has a whole
history of its own.  Each of those entries is moved into the list being
carried, and then the carried directory takes the signed-in account's
directory name.  Session files are named after their session, so two
accounts' sessions never collide.  An entry whose name is already taken
in the carried list is set aside instead of being written over, and
`move` names each entry it sets aside.  A directory that both have, such
as the `agent/` directory of agent-mode sessions, is merged the same way,
one entry at a time.

Besides one file per session, each account keeps a few files of its own,
and these can collide when both accounts have been used:

- `archived-sessions.idx` lists the sessions that are archived.  The
  carried list keeps its own, and the signed-in account's is set aside.
  Nothing is lost: each session file records whether the session is
  archived, and the app decides from that.  The app uses the index only
  to load archived sessions after the others, and rewrites it from the
  session files every time it loads them.
- `scheduled-tasks.json` holds the account's scheduled tasks.  It is not
  merged.  The carried list keeps its own tasks, and any the signed-in
  account had are only in the set-aside copy.
- Anything else `move` names is set aside the same way, and the carried
  copy is the one that is kept.

The directory it is set aside in is made fresh for each run, named after
the signed-in account's directory with `.superseded.` and six random
characters on the end:

```
.../claude-code-sessions/<account>/<org>.superseded.a4Kf2p/
```

A fresh directory per run is what makes switching between the same two
accounts more than once safe.  Under a single fixed name, the second
switch would write over what the first one set aside.

Nothing is deleted except the symbolic links described next.  Once the
app has come back up and the session list looks right, the set-aside
directories can be removed by hand.

If the signed-in account's directory turns out not to be empty after the
moves, `move` says so and leaves it alone rather than replacing it.  When
anything could not be moved, `move` says so, exits with a failure status,
and leaves the recorded account as it was, so running `move` again
carries on where it stopped.

`move` also undoes the layout the earlier version of this script left
behind.  That version made symbolic links from other accounts'
directories to the list.  A link like that holds no data, and `move`
removes every one it finds, in any account's directory, before anything
else.  It does so even when the list is already with the signed-in
account.  If the recorded directory is itself such a link, `move` carries
the directory the link leads to.  A link at the signed-in account's
directory that leads anywhere else is left alone: `move` checks for one
in both trees before changing anything, and stops if it finds one.
`status` lists every link it finds.

`test-move.sh` runs `move` through these cases in a scratch home
directory, with the check for a running app stubbed out.

## Sidebar groups

The Code tab's sidebar groups are not in the session directory, so `move`
does not carry them.  The claude.ai page that draws the sidebar keeps
them in its own local storage, under the key `dframe-store`, as a map
from `<account>/<org>` to that account's groups and the sessions filed
in each.  So each account keeps its own groups.  Switching back to an
account brings its groups back, with the sessions it had filed in them,
because sessions are filed by identifier and the identifiers do not
change when the list moves.

The page also keeps a record of which session is filed in which group,
and the app copies that record into its `claude_desktop_config.json`,
under `preferences.epitaxyPrefs["dframe-group-scopes"]`.  A group with
nothing filed in it is not in that record.

`groups` reads that record, changing nothing, and lists what each
account has filed in groups.  If the record cannot be read, or is not in
the form expected, it says so and fails.  A config with no record at all
is taken to mean that nothing has been filed in a group on this machine.

After moving the list, `move` lists the sessions the previous account had
filed in groups that the signed-in account has not filed the same way,
leaving out sessions that no longer exist.  It also leaves out archived
sessions, because the app's sidebar does not show archived sessions in
groups or let anyone file them there; `groups` still lists them.  If it
cannot read the record, it says so and still succeeds, because the list
has already moved.

A script cannot file sessions in groups.  The tools that create groups
and file sessions in them belong to the running app, which gives them
only to the Claude sessions it hosts, and `move` runs while the app is
quit.  So file the listed sessions in the sidebar yourself, making any
group that is missing, or have Claude in a Code session in the app do
it, as described under "Steps for Claude" below.  Those tools file
Code sessions; any other kind of item in the list has to be filed by
hand.  In the default permission mode, Claude asks before moving each
session.

`move` does not copy groups between accounts.  The page syncs
`dframe-store` to the account's settings on claude.ai, and merges the
server's copy back into it, so groups written into local storage from
outside could be replaced.  Writing to that storage, a LevelDB database,
from outside also risks the app treating it as corrupt and discarding
all of it, including drafts and settings.

## Sidebar layout

The sidebar lays sessions out in sections: Pinned, Routines and
Sessions, and one for each custom group.  Each section has settings of
its own: whether it is shown, whether it is collapsed, how it is sorted,
and which details its rows show.  These are kept per account, the way
groups are.  The page keeps them in `dframe-store`, under
`codeSidebarByScope`, as a map from `<account>/<org>` to that account's
sections.  So after a switch the sidebar takes the signed-in account's own
layout, and the same sessions can look organized differently: sorted by
last activity in one account and by date created in the other.

The app copies the layout into `claude_desktop_config.json`, under
`preferences.epitaxyPrefs["dframe-code-sections"]`.  The page reads that
copy only to lay out an account it has not laid out before.  Once an
account has a layout of its own, the page keeps it, so editing the copy
does not change the sidebar of an account already used on this machine,
and `move` does not try.

`layout` reads that copy, changing nothing, and lists each account's
built-in sections in sidebar order with their settings.  After moving the
list, `move` lists the settings the previous account had that the
signed-in account does not share.  If it cannot read the copy, it says
so and still succeeds, because the list has already moved.  Make the
settings in the sidebar's own menus, or have Claude in a Code session in
the app make them, as described under "Steps for Claude" below.  Custom
groups are listed by `groups`, not here.

## Steps for Claude

`for-claude` prints instructions for Claude, running in a Code session
in the app, to make the signed-in account's sidebar match that of the
account the session list was last moved from.  `move` records which
account that was, on a second line of the state file, and `record`
starts the state file afresh without it.  To copy from some other
account, name it as `<account>/<org>`, the way `layout` or `groups`
lists it:

```bash
./account-switch.sh for-claude <account>/<org>
```

It refuses to run until `move` has put the list with the signed-in
account, because until then the sidebar it would describe is empty.  It
also refuses an account it has no record of, and an account with two
sections of the same name, which the instructions could not tell apart.

The instructions use the app's sidebar tools.  Those tools belong to the
app, which gives them only to the Claude sessions it hosts.  The
instructions list the other account's sections in sidebar order, each
with its settings in the form the `list_sections` tool reports them.
Claude compares that list with what `list_sections` reports for the
signed-in account.  It first deletes each custom section that repeats
the name of an earlier one the list names, so that each name in the list
means one section.  Then it creates each section that is missing, files
the sessions, and gives each section its grouping, sorting and details.
Each account gives its custom sections identifiers of its own, so the
instructions name a custom section by its label, and Claude looks up its
identifier with `list_sections`.

Claude keeps each custom section that the list does not name, and names
it to the user, who can delete it if it is not wanted.  The list is made
from the copy in `claude_desktop_config.json`, which can leave out a
custom section that is empty, so a section missing from the copy may
still exist in the other account.  Claude also tells the user that such
a section may be missing from the sidebar.  Nothing on this machine is
known to tell an empty section from a deleted one, except
`list_sections`, which reports only the signed-in account's sections.

The instructions list every custom section and group the copy holds for
the other account, including one in which the sidebar shows nothing,
such as one whose sessions are all archived.  Sessions are filed by the
state their title names, so a section that is empty now is still where
sessions go when they reach that state.  Sections are matched with
groups by name, so the instructions refuse an account with two sections
or two groups of the same name.  They also tell Claude to finish every
step before it sends any session a message, such as one waking it up.

The instructions also give the calls that file each session the other
account had filed, with the same exceptions as `move`.  Unlike `move`,
they list a session or other item the signed-in account has already
filed in the same section, because that section may be a duplicate that
the instructions delete; filing a session where it already is changes
nothing.  Filing a pinned session unpins it, so they pin each such
session again.  A session is taken to be pinned when its file has
`isStarred` set.  On the machine
this was written for, the one such session was the one the sidebar
showed as pinned.  The tool that lists groups says that a pinned session
keeps its group, so pinning a session after filing it is taken not to
undo the filing.  Neither has been checked by filing a pinned session.

The instructions give a `set_view` call for each section that has
settings the tool makes: its grouping, what it is sorted by and in which
direction, and, for custom sections and Sessions, which details its rows
show.  `set_view` changes only the values that differ, so the
instructions give every call rather than having Claude compare them
first.  The tool sets the Sessions section's settings when it is given
no section.  It makes none of Pinned's, whose sessions the user orders
by dragging them.

The instructions list the changes the tools cannot make, for Claude to
ask the user to make in the sidebar:

- the order of the sections;
- whether each section is shown, and whether it is collapsed;
- any setting that `set_view` refuses or reports it did not apply;
- filing any item that is not a Code session.

Deleting a section that repeats a name takes the sessions filed in it
out of every section.  Otherwise the instructions leave alone a session
that only the signed-in account has filed, such as one started since the
switch.  A session is in one group at a time, so a session the two
accounts filed in different groups is moved to the group the other
account filed it in, and the instructions name the group it leaves.

`list_sections` reported a section with no recorded grouping as grouped
by nothing, for custom sections and for Routines, and the instructions
list such a section that way.  `list_sections` reports only whether
Pinned is shown and whether it is collapsed, and the instructions list Pinned the same
way.  The Sessions section is different.  With no grouping recorded
for it, `list_sections` reported it as grouped by folder on the machine
this was written for.  The `set_view` tool describes the grouping of the
Sessions section as that of the whole list, so that is taken to be where
the grouping came from.  The instructions give no grouping for such a
Sessions section, so the signed-in account's grouping of it stays as it
is.

## Recovering sessions the app failed to save

`recover` rebuilds the sidebar entries of sessions whose saves failed,
which is what happened to every session started while the directories
were linked.  Run it after `move`, with the app quit; it refuses to run
until the list is in place with the signed-in account.

```bash
./account-switch.sh recover            # report what would be written
./account-switch.sh recover --verify   # check the method, as below
./account-switch.sh recover --apply    # write it, with the app quit
```

It works from three records that were written regardless:

- The app's own log, `~/Library/Logs/Claude/main*.log`.  It names every
  session whose save failed, and records the changes the app made in
  memory: when a session started and in which directory, which
  transcript it was using, whether it was a fork or a spawned task and
  of which session, directory changes, stars, archiving, deletion,
  permission mode changes and whether the app refused them, which kind
  of change last set the title, and which pull requests were linked to
  the session or dismissed from it.
- The transcripts in `~/.claude/projects`, which hold each session's
  titles, model, effort, permission mode, the time of its last turn, and
  the addresses of the pull requests it mentioned.
- GitHub, which `recover` asks with the `gh` command for each linked
  pull request's branch, base branch and state.  If `gh` cannot read
  one, `recover` reports it and leaves that link out.

The app checks its session directory once per launch, so every change
from the launch that made the first failed save onwards was lost.
`recover` replays each session's logged changes from that launch up to
the session's last failed save.  It then brings the session's model,
effort and permission mode up to date from its transcript, where the
transcript is newer than the logged change.  It writes a new file for a
session that has none.  For a session whose file is out of date, it
changes only those fields, its time of last activity, and its linked
pull requests.  A field the app changed again and saved after the last
failed save keeps its saved value, and a session deleted since then is
left deleted.  `--apply` first copies each file it is about to replace
into a new directory next to the session directory, named
`<org>.before-recover.` and eight random characters, and says where.

Some fields are not in the log or the transcripts: the number of turns
completed, the branches the session wrote to, its earlier titles,
permissions granted during the session, and suggested background
tasks.  A session `recover` creates starts these empty, as a new session
does.  It takes the account's connector settings from the most recently
active session.

The log does not last.  The app keeps five log files of about 10 MB
each, which on the machine this was written for held three weeks.
`recover` warns when the log no longer reaches back to the launch that
made the first failed save, because the changes before the oldest line
are gone.

`--verify` checks the method on sessions whose files were saved, in two
ways.  First, it rebuilds every such session whose whole life is in the
log as if none of it had been saved, and compares each field with the
file.  On the machine this was written for, it rebuilt 261 sessions.
Every one matched its file in session and transcript identifiers,
earlier transcript identifiers, working directory, creation time, model,
effort, archived and starred state, title, title source, fork and spawn
parents, and permission mode.  The time of last activity matched in all
but one session, which was in use while the check ran.  The time a
session was last focused differed in 5 sessions, because the log does
not record every change of focus; that field only orders the "recently
viewed" list.  Linked pull requests are not compared, because that log
only records links from September 17 onwards.  Second, it replays each
saved session's logged history onto its own file, which should change
nothing.  Over 302 sessions, the only changes were to the time of last
activity of 4 sessions, each by under a minute, where the transcript's
last entry is later than the time the app recorded.

On that machine, `recover` found 81 sessions that had no file, 18 of
them active and 63 archived, and 23 older sessions to update, mostly to
archive or rename them.  It linked 43 of the recovered sessions to the
pull requests the log recorded for them.  Applied to a copy of the
session directory and then run again on the copy, it found nothing more
to write.

`test-recover.py` runs `recover` against a made-up log, transcripts and
session directory, with a stand-in for `gh`.  It covers each of the
behaviors above, including a refused permission mode, a transcript that
ends with a notice from the command line tool rather than the model, a
session deleted after its last failed save, and a log that no longer
reaches back far enough.

## What it deliberately does not touch

The transcripts, because they are not account-scoped and were never at
risk.  `recover` only reads them.

`skills-plugin`, which sits inside `local-agent-mode-sessions` alongside
the account directories.  It holds a cache the app downloads again, so
there is nothing to carry across.  It is also nested the other way round,
as `<org>/<account>`, which is why the script builds every path from an
account and an organization explicitly and never searches these
directories for things that look like account identifiers.

The `claude` command line tool, which keeps its own credentials in the
login keychain under `Claude Code-credentials`, separately from the
desktop app's encrypted token in `config.json`.  Signing the command line
tool in or out does not disturb the app, and this script does not read or
write either one.

## What was verified, and what was not

Verified on a real switch between two accounts:

- The first account's session directory survives a sign-out untouched.
  All 1084 files were still there afterwards.
- The app refuses to write through a symbolic link at its session
  directory.  Its log shows the `ENOTDIR` failure above for every save
  from the first launch after the directories were linked until the app
  quit five days later, and not one session file changed in that time.
  Reading the list through the link works, which is why the failure went
  unnoticed.  The code that opens the directory with `O_NOFOLLOW` is in
  the app bundle, version 2.2553.13.  The same code opens the directory
  only once per launch and then reuses the result, so a link made while
  the app is running appears to work until the app next starts.  In the
  log, the first failure came one second after that next start.
- `pgrep -f` does not reliably match the app's executable path, and
  reported the app as absent while it was plainly running.  The check in
  this script matches a captured `ps` listing instead.
- A switch where both accounts already had a history of their own, 218
  sessions and 45.  All 45 of the second account's sessions came across,
  and the app listed the second account's 36 archived sessions as
  archived, not active.
- The app decides whether a session is archived from the `isArchived`
  flag in the session's own file.  This is from reading the app's code,
  version 2.2553.13: it loads the sessions `archived-sessions.idx` lists
  after the others, and when loading is done it rewrites the index from
  the loaded sessions.
- `test-move.sh` passes.  It covers a switch where the signed-in account
  already had sessions, an archive index and agent-mode sessions of its
  own, and the switch back.  It covers three accounts, one switch with
  `move` forgotten, and the links the earlier version left, including a
  recorded directory that is itself a link and a link at another account
  while the list is already in place.  It checks that a link to an
  unrelated directory is left alone, that a link found in one tree stops
  the move before anything changes and that a rerun then completes, and
  that `move` lists only the group filings the signed-in account lacks,
  naming the account the list came from.
- Where sidebar groups are kept.  On the machine this was written for,
  the groups the app's own sidebar tools reported for each account
  matched `dframe-store` in local storage.  The filings, and not the
  empty groups, matched the record in `claude_desktop_config.json`,
  which included a group created an hour before.  The first account's
  group was still there after switching to the second and back.  That
  the page syncs `dframe-store` with claude.ai and merges the server's
  copy is from reading the page's code, not from observation.
- Claude recreated the second account's one group in the first account
  with its sidebar tools, and `groups` then showed the filing in both.
  `test-groups.py` checks `groups` on made-up records: the order within
  a group, titles taken from the session directory rather than a backup
  of it, items that are not Code sessions, empty groups left out, only
  missing filings listed after a switch, archived sessions left out of
  that list, and records it cannot read or does not recognize.
- In version 2.31226.1, the app's sidebar tools refused to file an
  archived session in a group, saying archived sessions are not shown in
  groups.
- Where the sidebar layout is kept, in version 2.42304.0.
  `codeSidebarByScope` in `dframe-store` held a layout for each of the two
  accounts used on the machine, one sorting the Sessions section by date
  created and the other by last activity, and each matched its copy in
  `claude_desktop_config.json`.  The app's sidebar tools reported the
  signed-in account's.  That the page lays out an account from the copy
  only once, and keeps its own layout afterwards, is from reading the
  page's code, not from observation.  `test-layout.py` checks `layout` on
  made-up records, and `test-move.sh` checks that `move` lists a setting
  that differs and says nothing when the layouts match.
- A real switch to an account that sorted its Sessions section differently,
  in version 2.42304.0.  `move` listed that one setting.  On reopening, the
  app's sidebar tools reported the signed-in account's own sorting, Claude
  set it with them, and `layout` then showed the two accounts alike.
- `for-claude` on the machine this was written for, in version
  2.42304.0, compared with what `list_sections` reported for the
  signed-in account.  The built-in sections' identifiers, the custom
  sections' names, and each section's settings were in the same form,
  and with no grouping recorded, sections were reported as described
  under "Steps for Claude".  `test-steps.py` checks the instructions on
  made-up records, including that they list sections the sidebar shows
  nothing in, keep the sections the other account's record lacks, delete
  duplicates before creating any, and come before messaging any session,
  and `test-move.sh` checks that `move` records the account `for-claude`
  copies from, and that a second `move` keeps it.
- In version 19.28495.1, `list_sections` reported, for Routines, custom
  sections and Sessions, how each is grouped and what it is sorted by in
  which direction.  It reported which details rows show for custom
  sections and Sessions, and only whether it is shown and collapsed for
  Pinned.  `set_view`, given the values each section already had,
  accepted each of those settings for Routines and for a custom section
  by their ids, and for Sessions with no section, and reported that
  nothing changed.  Showing metadata in one custom section changed
  only that section in what `list_sections` then reported, and showing
  metadata or side chats with no section given changed only the
  Sessions section.  Both
  were then switched off again.  `set_view` also accepted a direction
  without what to sort by.  For Pinned it refused, saying the user
  orders pins by dragging them.  The description of `set_view` says
  that only the user shows or hides a section.  No sidebar tool
  collapses a section or changes the order of sections.  `for-claude`
  then gave the calls described under "Steps for Claude".
  `test-steps.py` checks those calls on made-up records, and
  `test-move.sh` checks one for a record whose built-in sections have
  no name.
- That the copy in `claude_desktop_config.json` can leave out an empty
  section.  On December 15, 2026, `for-claude` did not list the other
  account's "📡" section.  The app's tools reported that section on
  December 14, holding a session, and on December 21, with the same
  identifier and holding none.  On December 23 neither the copy nor
  `dframe-store` held it for that account.  Why the copy sometimes
  leaves out an empty section is not known: on the same day it held the
  signed-in account's empty "📡" section, though not among its groups.
- In version 18.35363.2, `delete_section` removed a custom section and
  left its sessions in the Sessions section, and `move_sessions` then
  filed them in another section.
- `move` and then `recover --apply` on the machine where the failure
  happened.  `move` removed the two links, and `recover` wrote the 81
  missing sessions and updated 23.  On relaunch the app loaded all 1163
  session files, 23 active and 1140 archived, recovered sessions resumed
  their conversations, and no save has failed since.

Not verified, and worth knowing:

- Whether the app re-reads the session directory while running, or only
  at startup.  The instructions above say to quit and reopen the app,
  which is correct either way.
- Whether future versions of the app keep this layout, or the log lines
  `recover` reads.  Nothing here is a published interface.  A version
  that changes where the session list lives will break `move`, and
  `status` will show it: the entry counts will not match what the
  sidebar shows.  A version that changes the log lines will make
  `recover --verify` report mismatches.
- Whether the app draws the sidebar the same way for every organization.
  Some of its local state is keyed by organization, such as whether
  session presets are offered, so a feature can be on for one account and
  off for another.  That is decided by the app and the account, and no
  file this script moves carries it.  Session presets themselves are kept
  per account, in `ccd-session-presets.json`, and `move` does not carry
  them either.
