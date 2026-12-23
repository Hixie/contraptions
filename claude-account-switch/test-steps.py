#!/usr/bin/env python3
# Tests for sidebar-steps.py, run against a made-up app support directory.
#
#   ./test-steps.py

import json
import os
import subprocess
import sys
import tempfile

HERE = os.path.dirname(os.path.abspath(__file__))
A = "aaaaaaaa-0000-0000-0000-000000000001/aaaaaaaa-0000-0000-0000-0000000000a0"
B = "bbbbbbbb-0000-0000-0000-000000000002/bbbbbbbb-0000-0000-0000-0000000000b0"
C = "cccccccc-0000-0000-0000-000000000003/cccccccc-0000-0000-0000-0000000000c0"
FAILURES = []


def check(got, want, what):
    if got == want:
        print("  ok: %s" % what)
    else:
        print("  FAIL: %s\n    got:  %r\n    want: %r" % (what, got, want))
        FAILURES.append(what)


def section(kind, order, name="", **fields):
    record = {"id": kind if not name else "id-" + name, "kind": kind, "v": 2, "name": name,
              "order": order, "sortBy": "recency", "ascending": False, "collapsed": False,
              "shown": True, "show": {"metadata": False, "emptyGroups": False, "sideChats": False}}
    record.update(fields)
    return record


def write_config(support, sections, filings):
    with open(os.path.join(support, "claude_desktop_config.json"), "w") as f:
        json.dump({"preferences": {"epitaxyPrefs": {"dframe-code-sections": sections,
                                                    "dframe-group-scopes": filings}}}, f)


def session(support, sid, **fields):
    directory = os.path.join(support, "claude-code-sessions", *B.split("/"))
    os.makedirs(directory, exist_ok=True)
    with open(os.path.join(directory, sid + ".json"), "w") as f:
        json.dump(fields, f)


def run(support, *args):
    out = subprocess.run([sys.executable, os.path.join(HERE, "sidebar-steps.py"), support, *args],
                         capture_output=True, text=True)
    return out.returncode, out.stdout, out.stderr


def step(out, number):
    """The lines of step `number`, without its number."""
    lines = out.split("\n\n%d. " % number, 1)[1].split("\n\n", 1)[0].splitlines()
    return [line.strip() for line in lines]


def rows(out):
    """The sections the steps list, as (section, settings)."""
    block = out.split("as list_sections reports them:\n\n", 1)[1].split("\n\n", 1)[0]
    return [(line.split("  {")[0].strip(), json.loads("{" + line.split("  {", 1)[1]))
            for line in block.splitlines()]


def main():
    with tempfile.TemporaryDirectory() as support:
        session(support, "local_s1", title="Pinned work", isStarred=True)
        session(support, "local_s2", title="Old work", isArchived=True)
        session(support, "local_s3", title="Later work")
        session(support, "local_s4", title="Settled work")
        session(support, "local_s5", title="Old unlisted work", isArchived=True)
        layouts = {
            A: {"sections": [section("pinned", 0), section("routines", 1, shown=False),
                             section("manual", 2, "Blocked", groupBy="date", collapsed=True,
                                     show={"metadata": True}),
                             section("manual", 3, "Later"),
                             section("manual", 4, "Done", ascending=True, show={"metadata": True}),
                             section("future", 5, "From a later version"),
                             section("sessions", 6, groupBy="project", sortBy="created")]},
            B: {"sections": [section("pinned", 0), section("routines", 1, shown=False),
                             section("sessions", 2), section("manual", 3, "Later", groupBy="date"),
                             section("manual", 4, "Mine")]},
        }
        filings = {
            A: {"groups": [{"id": "g1", "name": "Blocked"}, {"id": "g2", "name": "Later"},
                           {"id": "g3", "name": "Unlisted"}, {"id": "g4", "name": "Done"},
                           {"id": "g5", "name": "Unlisted and done"}],
                "assignments": {"code:local_s1": "g1", "code:local_s2": "g4", "code:local_gone": "g4",
                                "chat:c9": "g1", "code:local_s3": "g3", "code:local_s4": "g2",
                                "chat:c5": "g2", "code:local_s5": "g5"}},
            B: {"groups": [{"id": "h1", "name": "Mine"}, {"id": "h2", "name": "Later"}],
                "assignments": {"code:local_s3": "h1", "code:local_s4": "h2", "chat:c5": "h2"}},
        }
        write_config(support, layouts, filings)

        print("== steps to copy one account's sidebar to another")
        code, out, _ = run(support, A, B, "a@example.com")
        check(code, 0, "succeeds")
        check(out.splitlines()[3:5], ["  Signed in as: " + B, "  Copy from:    a@example.com (%s)" % A],
              "names both accounts")
        fixed = {"collapsed": False, "shown": True}
        view = {"group_by": "none", "sort_by": "recency", "ascending": False}
        check([(r, list(settings.items())) for r, settings in rows(out)], [
            ("pinned", list(fixed.items())),
            ("routines", list(dict(fixed, shown=False, **view).items())),
            ('"Blocked"', list(dict(fixed, collapsed=True, **dict(view, group_by="date"),
                                    show_metadata=True).items())),
            ('"Later"', list(dict(fixed, **view, show_metadata=False).items())),
            ('"Done"', list(dict(fixed, **dict(view, ascending=True), show_metadata=True).items())),
            ("sessions", list(dict(fixed, group_by="project", sort_by="created", ascending=False,
                                   show_metadata=False, show_empty_groups=False,
                                   show_side_chats=False).items())),
            ('"Unlisted"', []),
            ('"Unlisted and done"', []),
        ], "lists the sections in order with the settings list_sections reports for each kind, "
           "taking no recorded grouping as none except for Sessions, ignoring sections of kinds "
           "it does not know, and listing a custom section or group holding nothing the "
           "sidebar shows")
        check(out.index("before you send any session a message") < out.index("\n\n1. "), True,
              "says to finish the steps before messaging any session")
        check(step(out, 1), ["Call list_sections."], "starts by listing the sections")
        check(" ".join(step(out, 2)).startswith(
                  'For each section of kind "manual" that list_sections reports, call '
                  "delete_section with its id if its name is written in quotes above and a "
                  'section of kind "manual" that list_sections reports before it has the same '
                  "name."), True,
              "then deletes the duplicates of sections it lists")
        check("Delete no other section, even one whose name is not written above:"
              in step(out, 2), True,
              "and keeps the sections the other account's record does not hold")
        check(step(out, 3)[0].startswith("For each section above written in quotes"), True,
              "then creates the sections that are missing")
        check(step(out, 4)[2:], [
            'move_sessions {"section_id": <id of "Blocked">, "session_ids": ["local_s1"]}',
            "local_s1  Pinned work",
            'move_sessions {"section_id": <id of "Later">, "session_ids": ["local_s4"]}',
            "local_s4  Settled work",
            'move_sessions {"section_id": <id of "Unlisted">, "session_ids": ["local_s3"]}',
            'local_s3  Later work  (leaving "Mine")',
            "move_sessions unpins each pinned session it moves.  Pin these again:",
            'set_pinned {"session_id": "local_s1", "pinned": true}',
        ], "files the sessions, leaving out archived ones, including one already in its "
           "section in case that section is a duplicate the steps delete, naming the group a "
           "session leaves but not one it stays in, and pins pinned ones again")
        check(step(out, 5)[3:], [
            'set_view {"section_id": "routines", "group_by": "none", "sort_by": "recency", '
            '"ascending": false}',
            'set_view {"section_id": <id of "Blocked">, "group_by": "date", '
            '"sort_by": "recency", "ascending": false, "show_metadata": true}',
            'set_view {"section_id": <id of "Later">, "group_by": "none", '
            '"sort_by": "recency", "ascending": false, "show_metadata": false}',
            'set_view {"section_id": <id of "Done">, "group_by": "none", '
            '"sort_by": "recency", "ascending": true, "show_metadata": true}',
            'set_view {"group_by": "project", "sort_by": "created", "ascending": false, '
            '"show_metadata": false, "show_empty_groups": false, "show_side_chats": false}',
        ], "then sets the grouping, sorting, direction and details of each section that takes "
           "them, Sessions with no section_id, and nothing for Pinned or a section with no "
           "recorded settings")
        check(step(out, 5)[0].startswith("Call list_sections again."), True,
              "and lists the sections first, to know the ids of those just created")
        check(" ".join(step(out, 6)), "Call list_sections again.  The sidebar tools cannot "
              "change the order of the sections, nor whether a section is collapsed or shown.  "
              "Ask the user to make the changes below in the sidebar, by dragging sections and "
              "from each section's menu: - Put the sections in the order above, if "
              "list_sections reports them in a different order relative to each other. "
              "- Make collapsed and shown what they are above, for each section where "
              "list_sections reports a different value. - Make each setting above that set_view "
              "refused or named in not_applied, if any. "
              '- File this in the section "Blocked": chat item  [c9] '
              '- File this in the section "Later": chat item  [c5]',
              "asks the user for only what the tools cannot do, including filing an item where "
              "it already is in case that section is a duplicate the steps delete")
        check(" ".join(step(out, 7)), "Tell the user what changed, and what is left for them to "
              'do.  Name any section of kind "manual" whose name is not written above, and say '
              "that you kept it and that the user can delete it if it is not wanted.  Say too "
              "that an empty section of the other account may be missing from the list above, "
              "and so from this sidebar.",
              "ends by reporting to the user, including the sections it kept and those the "
              "list may lack")
        check('"Mine"' in dict(rows(out)), False,
              "lists no section that only the signed-in account has, so that step 7 names it")
        check(("local_s2" in out, "local_s5" in out, "local_gone" in out), (False, False, False),
              "files no archived session nor one that no longer exists")

        print("== an account named only by its directory")
        code, out, _ = run(support, B, A)
        check((code, "Copy from:    %s\n" % B in out), (0, True), "names it by its directory")
        check(step(out, 5)[3:], [
            'set_view {"section_id": "routines", "group_by": "none", "sort_by": "recency", '
            '"ascending": false}',
            'set_view {"sort_by": "recency", "ascending": false, "show_metadata": false, '
            '"show_empty_groups": false, "show_side_chats": false}',
            'set_view {"section_id": <id of "Later">, "group_by": "date", '
            '"sort_by": "recency", "ascending": false, "show_metadata": false}',
            'set_view {"section_id": <id of "Mine">, "group_by": "none", '
            '"sort_by": "recency", "ascending": false, "show_metadata": false}',
        ], "sets that account's own settings, in its own order")

        print("== accounts it cannot copy from")
        code, out, err = run(support, A + "x", B)
        check((code, "nothing is recorded about the sidebar of" in err), (1, True),
              "an account with nothing recorded fails")
        layouts[A]["sections"].append(section("manual", 7, "Blocked"))
        write_config(support, layouts, filings)
        code, out, err = run(support, A, B)
        check((code, 'more than one section named "Blocked"' in err), (1, True),
              "two sections with the same name fail")
        layouts[A]["sections"].pop()
        layouts[A]["sections"] += [section("manual", 7, "Later"), section("manual", 8, "Done")]
        filings[A]["groups"].append({"id": "g6", "name": "Done"})
        filings[A]["assignments"]["code:local_gone2"] = "g6"
        write_config(support, layouts, filings)
        code, out, err = run(support, A, B)
        check((code, 'more than one section named "Done", "Later"' in err), (1, True),
              "two sections or groups with the same name fail even when the sidebar shows "
              "nothing in them")
        layouts[A]["sections"][-2:] = []
        filings[A]["groups"].pop()
        filings[A]["groups"].append({"id": "g6", "name": "Blocked"})
        write_config(support, layouts, filings)
        code, out, err = run(support, A, B)
        check((code, 'more than one section named "Blocked"' in err), (1, True),
              "two groups with the same name fail when one shows nothing")
        filings[A]["groups"].pop()
        del filings[A]["assignments"]["code:local_gone2"]
        layouts[A]["sections"].append(section("manual", 7, "Sessions"))
        filings[A]["groups"].append({"id": "g5", "name": "Sessions"})
        filings[A]["assignments"]["chat:c8"] = "g5"
        write_config(support, layouts, filings)
        code, out, _ = run(support, A, B)
        check(('"Sessions"' in dict(rows(out)), "sessions" in dict(rows(out))), (True, True),
              "a section named like a built-in one is told apart from it, and one holding "
              "only items that are not Code sessions is listed")
        layouts[A]["sections"].pop()
        layouts[A]["sections"].append(section("manual", 7, "📡 ✅"))
        write_config(support, layouts, filings)
        code, out, _ = run(support, A, B)
        check(('"📡 ✅"' in dict(rows(out)), 'set_view {"section_id": <id of "📡 ✅">' in out,
               "\\u" in out), (True, True, False),
              "writes a name outside ASCII as list_sections does, not as escapes")
        layouts[A]["sections"].pop()

        print("== an account with groups but no recorded layout")
        filings[C] = {"groups": [{"id": "k1", "name": "Mine"}], "assignments": {"code:local_s3": "k1"}}
        write_config(support, layouts, filings)
        code, out, _ = run(support, C, B)
        check((code, rows(out), "set_view" in out), (0, [('"Mine"', {})], False),
              "lists its groups with no settings, and gives no set_view call nor asks the user "
              "for a value set_view refused")
        del filings[C]

        print("== many sessions to file")
        for i in range(101):
            session(support, "local_m%03d" % i, title="Many")
        filings[A] = {"groups": [{"id": "g1", "name": "Mine"}],
                      "assignments": {"code:local_m%03d" % i: "g1" for i in range(101)}}
        write_config(support, layouts, filings)
        code, out, _ = run(support, A, B)
        calls = [line for line in out.splitlines() if line.strip().startswith("move_sessions {")]
        check([len(json.loads(c.split('"session_ids": ')[1][:-1])) for c in calls], [100, 1],
              "splits them into calls of at most 100")

        print("== records it cannot read")
        with open(os.path.join(support, "claude_desktop_config.json"), "w") as f:
            f.write("{ not json")
        code, out, err = run(support, A, B)
        check((code, "could not read" in err), (1, True), "an unreadable config fails")

    print()
    if FAILURES:
        print("%d failed." % len(FAILURES))
        sys.exit(1)
    print("All tests passed.")


if __name__ == "__main__":
    main()
