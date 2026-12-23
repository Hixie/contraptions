#!/usr/bin/env python3
# Print steps for Claude, running in a Code session in the Claude desktop app,
# to make one account's Code sidebar match another's: its sections, the
# sessions filed in each, and each section's settings.
#
# The first account's sidebar is read from the copy the app keeps in
# claude_desktop_config.json, as sidebar-groups.py and sidebar-layout.py read
# it.  The steps list its sections and their settings, for Claude to compare
# with what the app's sidebar tools report and to set with those tools.
# Settings those tools cannot make are listed for Claude to ask the user to
# make.  The steps list every section the copy holds, even one in which the
# sidebar shows nothing, and have Claude create the custom sections that are
# missing and file the sessions, all before it messages any session.
#
# The copy can leave out a custom section that is empty, so a section it does
# not hold may still exist in the first account.  The steps have Claude keep
# each such section and name it to the user.  They delete only a section that
# repeats the name of an earlier one the steps list.
#
#   sidebar-steps.py <support-dir> <from account/org> <to account/org> [<name of from>]

import importlib.util
import json
import os
import sys

HERE = os.path.dirname(os.path.abspath(__file__))


def load(name):
    spec = importlib.util.spec_from_file_location(name.replace("-", "_"),
                                                  os.path.join(HERE, name + ".py"))
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


groups = load("sidebar-groups")
layout = load("sidebar-layout")

BATCH = 100
# The settings set_view makes for each kind of section, under the names
# list_sections reports them by.  list_sections also reports whether each
# section is collapsed and whether it is shown, which no tool changes.
SETTABLE = {"pinned": (),
            "routines": ("group_by", "sort_by", "ascending"),
            "manual": ("group_by", "sort_by", "ascending", "show_metadata"),
            "sessions": ("group_by", "sort_by", "ascending", "show_metadata",
                         "show_empty_groups", "show_side_chats")}
FIXED = ("collapsed", "shown")


def fields(section):
    """A section's settings as list_sections reports them."""
    values = layout.fields(section)
    return {k: values[k] for k in FIXED + SETTABLE[section["kind"]] if k in values}


def view(section, values):
    """The set_view call that gives a section these settings.  The Sessions
    section's are those set_view sets when given no section_id."""
    kind = section["kind"]
    where = {} if kind == "sessions" else {
        "section_id": quote(kind) if kind in layout.BUILT_IN else section_id(section["name"])}
    return call("set_view", **where, **{k: quote(v) for k, v in values.items()})


def quote(value):
    """A value as JSON, with any character outside ASCII written as itself,
    as list_sections writes it."""
    return json.dumps(value, ensure_ascii=False)


def ref(section):
    """How the steps write a section: a built-in one by its id, and a custom
    one by its name in quotes."""
    return section["kind"] if section["kind"] in layout.BUILT_IN else quote(section["name"])


def section_id(name):
    return "<id of %s>" % quote(name)


def call(tool, **args):
    return "%s {%s}" % (tool, ", ".join("%s: %s" % (quote(k), v) for k, v in args.items()))


def main():
    if len(sys.argv) not in (4, 5):
        sys.exit("usage: sidebar-steps.py <support-dir> <from account/org> <to account/org> "
                 "[<name of from>]")
    support, source, target = sys.argv[1:4]
    who = sys.argv[4] if len(sys.argv) == 5 else source
    sections = layout.sections(support)
    scopes = groups.filings(support)
    known = groups.sessions(support)
    if source not in sections and source not in scopes:
        sys.exit("nothing is recorded about the sidebar of %s" % source)
    want = sections.get(source, [])
    refs = [ref(s) for s in want]
    named = [quote(name) for name, _ in scopes.get(source, [])]
    for names in (refs, named):
        twice = sorted({r for r in names if names.count(r) > 1})
        if twice:
            sys.exit("%s has more than one section named %s; rename all but one so the "
                     "steps can tell them apart" % (who, ", ".join(twice)))
    # Every group is a section too, whether or not the layout's copy lists it.
    rows = [(r, fields(s)) for r, s in zip(refs, want)]
    rows += [(r, {}) for r in named if r not in refs]
    # Every filing is listed, not only those the signed-in account lacks, so
    # that a session in a section the steps delete is filed again.
    filings = groups.missing(scopes, known, source)

    filed = {m: name for name, members in scopes.get(target, []) for m in members}
    moves, pins, by_hand = [], [], []
    for name, members in filings:
        code = [m[len("code:"):] for m in members if m.startswith("code:")]
        for i in range(0, len(code), BATCH):
            moves.append((call("move_sessions", section_id=section_id(name),
                               session_ids=quote(code[i:i + BATCH])),
                          ["%s  %s%s" % (sid, known["code:" + sid].get("title") or "(untitled)",
                                          "  (leaving %s)" % quote(filed["code:" + sid])
                                          if filed.get("code:" + sid, name) != name else "")
                           for sid in code[i:i + BATCH]]))
        pins += [call("set_pinned", session_id=quote(sid), pinned="true")
                 for sid in code if known["code:" + sid].get("isStarred")]
        by_hand += ["File this in the section %s: %s" % (quote(name), groups.describe(m, known))
                    for m in members if not m.startswith("code:")]

    views = [view(s, values) for s in want
             if (values := {k: v for k, v in fields(s).items() if k not in FIXED})]
    if views:
        by_hand.insert(0, "Make each setting above that set_view refused or named in\n"
                          "     not_applied, if any.")

    print("Steps for Claude: make the Code sidebar of the account the Claude app is")
    print("signed in as match the layout and grouping of another account.")
    print()
    print("  Signed in as: %s" % target)
    print("  Copy from:    %s" % (source if who == source else "%s (%s)" % (who, source)))
    print()
    print("Use the app's sidebar tools, whose names start with mcp__ccd_sidebar__.")
    print("Do every step below before you send any session a message, such as one")
    print("waking it up.")
    print("Below, a built-in section is written as its id: pinned, routines or")
    print("sessions.  Any other section is written as its name in quotes.  Its id,")
    print('written <id of "NAME">, is the id of the first section of kind "manual"')
    print("named NAME that list_sections reports.")
    print()
    print("These are the sections recorded for the other account, in sidebar order,")
    print("with their settings as list_sections reports them:")
    print()
    width = max(len(r) for r, _ in rows) if rows else 0
    for r, settings in rows:
        print("  %-*s  %s" % (width, r, quote(settings)))
    steps = [["Call list_sections."]]
    steps.append(["For each section of kind \"manual\" that list_sections reports, call",
                  "   delete_section with its id if its name is written in quotes above",
                  "   and a section of kind \"manual\" that list_sections reports before it",
                  "   has the same name.",
                  "   Delete these even if they hold sessions: their sessions go back to",
                  "   the sessions section, and the steps below file each one the other",
                  "   account filed.",
                  "   Delete no other section, even one whose name is not written above:",
                  "   the other account may have it too, because the record these steps",
                  "   are made from can leave out a section that is empty."])
    steps.append(["For each section above written in quotes that list_sections does not",
                  "   report, in the order above, call create_section with its name."])
    if moves:
        step = ["File these sessions.  In the default permission mode, the app asks the",
                "   user to approve each move."]
        for line, titles in moves:
            step += ["   " + line] + ["       " + t for t in titles]
        if pins:
            step += ["   move_sessions unpins each pinned session it moves.  Pin these again:"]
            step += ["   " + line for line in pins]
        steps.append(step)
    if views:
        steps.append(["Call list_sections again.  Give the sections their grouping, sorting",
                      "   and details.  set_view changes only the values that differ.  It sets",
                      "   the sessions section's values when given no section_id."] +
                     ["   " + line for line in views])
    steps.append(["Call list_sections again.  The sidebar tools cannot change the order",
                  "   of the sections, nor whether a section is collapsed or shown.  Ask",
                  "   the user to make the changes below in the sidebar, by dragging",
                  "   sections and from each section's menu:",
                  "   - Put the sections in the order above, if list_sections reports them",
                  "     in a different order relative to each other.",
                  "   - Make collapsed and shown what they are above, for each section",
                  "     where list_sections reports a different value."] +
                 ["   - " + line for line in by_hand])
    steps.append(["Tell the user what changed, and what is left for them to do.  Name",
                  "   any section of kind \"manual\" whose name is not written above, and",
                  "   say that you kept it and that the user can delete it if it is not",
                  "   wanted.  Say too that an empty section of the other account may be",
                  "   missing from the list above, and so from this sidebar."])
    for i, step in enumerate(steps, 1):
        print()
        print("%d. %s" % (i, step[0]))
        for line in step[1:]:
            print(line)


if __name__ == "__main__":
    main()
