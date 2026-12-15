"""Read Antigravity transcript, annotation, and summary records."""
from collections import defaultdict
from itertools import dropwhile, groupby
import json
import math
from pathlib import Path
import re
import shlex
import sqlite3

from reporting import footer, jsonlines, sqlite_rows, stamp

_SUBAGENT_CREATED_RE = re.compile(
    r'Created the following subagent:\s*\{[^}]*"conversationId"\s*:\s*"([^"]+)"',
    re.DOTALL,
)
_PBTXT_TOKEN_RE = re.compile(
    r'#[^\n]*|([A-Za-z_]\w*)\s*:\s*|("(?:[^"\\]|\\.)*"|\'(?:[^\'\\]|\\.)*\')|(\{|<)|(\}|>)|(["\'])'
)
_PBTXT_ESCAPE_RE = re.compile(
    r'((?:\\[0-7]{1,3}|\\x[0-9a-fA-F]{2})+)|\\(u[0-9a-fA-F]{4}|U[0-9a-fA-F]{8}|.)'
)
_ENV_ASSIGN_RE = re.compile(r'[A-Za-z_]\w*=.*')
_CMD_SEPARATORS = {';', '&&', '||', '|', '&', '(', ')', '\n'}
_SIMPLE_ESCAPES = {'a': '\a', 'b': '\b', 'f': '\f', 'n': '\n', 'r': '\r',
                   't': '\t', 'v': '\v', '"': '"', "'": "'", '\\': '\\'}


def has_usage(usage):
    return any((usage.get(k) or 0) > 0 for k in ('input_tokens', 'cache_read_tokens', 'output_tokens'))


def _decode_pbtxt_string(raw):
    """Decode protobuf text-format string escapes, including octal/hex UTF-8 bytes."""
    def replace(match):
        raw_bytes, esc = match.group(1), match.group(2)
        if raw_bytes:
            parts = raw_bytes.split('\\')[1:]
            return bytes(int(p[1:], 16) if p[0] == 'x' else int(p, 8) for p in parts).decode('utf-8')
        if esc[0] in ('u', 'U'):
            return chr(int(esc[1:], 16))
        if esc not in _SIMPLE_ESCAPES:
            raise ValueError(f'invalid pbtxt escape \\{esc}')
        return _SIMPLE_ESCAPES[esc]

    return _PBTXT_ESCAPE_RE.sub(replace, raw)


def pbtxt_title(path):
    """Return the top-level title string from a protobuf text annotation file."""
    if not path.is_file():
        return None
    text = path.read_text()
    stack = []
    expect_title = False
    parts = []
    found = None
    pairs = {'{': '}', '<': '>'}

    def finish_title():
        nonlocal expect_title, found
        if expect_title and found is None:
            joined = ''.join(parts)
            if joined:
                found = joined
        expect_title = False

    for match in _PBTXT_TOKEN_RE.finditer(text):
        field, quoted, opening, closing, stray_quote = match.groups()
        if stray_quote:
            raise ValueError(f'{path}: unclosed string in pbtxt')
        if opening:
            if not stack:
                finish_title()
            stack.append(pairs[opening])
            expect_title = False
        elif closing:
            if not stack or stack.pop() != closing:
                raise ValueError(f'{path}: unmatched closing delimiter in pbtxt')
            expect_title = False
        elif quoted is not None:
            if expect_title and found is None:
                parts.append(quoted[1:-1])
        elif field is not None and not stack:
            finish_title()
            if found is None:
                parts.clear()
            expect_title = field == 'title'
    if stack:
        raise ValueError(f'{path}: unclosed delimiter in pbtxt')
    finish_title()
    return _decode_pbtxt_string(found) if found else None


def _decode_arg(value):
    if value is None:
        return ''
    try:
        value = value + ''
    except TypeError as error:
        raise ValueError(f'expected string tool argument, got {type(value).__name__}') from error
    if value.startswith('"'):
        try:
            return json.loads(value)
        except ValueError:
            pass
    return value


def title_call(command):
    """Return any non-empty title strings set by `antigravity-session title`."""
    if 'antigravity-session' not in (command or ''):
        return []
    try:
        lexer = shlex.shlex(command, posix=True, punctuation_chars='();<>|&\n')
        lexer.whitespace = ' \t\r'
        lexer.whitespace_split = True
        lexer.commenters = ''
        tokens = list(lexer)
    except ValueError:
        return []
    titles = []
    for is_sep, group in groupby(tokens, key=_CMD_SEPARATORS.__contains__):
        if is_sep:
            continue
        seg = list(dropwhile(_ENV_ASSIGN_RE.fullmatch, group))
        if len(seg) < 2 or Path(seg[0]).name != 'antigravity-session' or seg[1] != 'title':
            continue
        args = iter(seg[2:])
        for arg in args:
            if arg == '--':
                arg = next(args, '')
                if arg:
                    titles.append(arg)
                break
            if arg == '--groups-file' or arg.startswith(('<', '>')):
                next(args, None)
                continue
            if not arg.startswith('-'):
                if arg:
                    titles.append(arg)
                break
    return titles


def _load_database(root):
    db_path = root / 'conversation_summaries.db'
    if not db_path.exists():
        return {}, {}
    db = sqlite3.connect(db_path.resolve().as_uri() + '?mode=ro', uri=True)
    db.row_factory = sqlite3.Row
    try:
        summaries = {
            row['conversation_id']: row
            for row in sqlite_rows(db, 'conversation_summaries',
                                   ['conversation_id', 'title', 'parent_conversation_id', 'nesting_depth'])
        }
        table_parents = {
            row['conversation_id']: row['parent_id']
            for row in sqlite_rows(db, 'conversation_parents', ['conversation_id', 'parent_id'])
        }
    finally:
        db.close()
    return summaries, table_parents


def _record_parent(parent_for, child, parent):
    if not parent or child == parent:
        return
    old = parent_for.get(child)
    if old and old != parent:
        raise ValueError(f'conflicting parent lineage for {child}: {old} vs {parent}')
    parent_for[child] = parent


def _merge_parents(sources):
    parent_for = {}
    for mapping in sources:
        for cid, parent in mapping.items():
            _record_parent(parent_for, cid, parent)
    return parent_for


def _token_count(entry, key, path, line_number):
    value = entry.get(key)
    if value is None:
        return 0
    if isinstance(value, bool) or not isinstance(value, (int, float)) or not math.isfinite(value):
        raise ValueError(f'{path}:{line_number}: invalid token count')
    if value < 0:
        raise ValueError(f'{path}:{line_number}: negative token count')
    return value


def read(root, start, end, asof):
    root = Path(root).expanduser()
    paths = sorted((root / 'brain').glob('*/.system_generated/logs/transcript.jsonl'))
    if not paths:
        raise ValueError(f'no Antigravity session files found in {root}')
    summaries, table_parents = _load_database(root)

    requests = []
    turns = []
    turns_by_conv = defaultdict(list)
    request_turn = {}
    agent_links = defaultdict(list)
    transcript_parents = {}
    tool_titles = defaultdict(list)
    user_activity = defaultdict(list)

    for path in paths:
        cid = path.parts[-4]
        pending = []
        turn_start = 0
        last_subagent_req = None

        def finish(footer_emoji=None, end_ts=0):
            nonlocal pending, turn_start
            if not pending:
                turn_start = 0
                return
            idx = len(turns)
            turns.append({
                'cid': cid,
                'start': turn_start or pending[0]['ts'],
                'end': end_ts or pending[-1]['ts'],
                'footer': footer_emoji,
            })
            turns_by_conv[cid].append(idx)
            for req in pending:
                request_turn[req['id']] = idx
            pending = []
            turn_start = 0

        for line_number, entry in jsonlines(path):
            typ = entry.get('type')
            raw_ts = entry.get('created_at')
            if not raw_ts:
                if typ == 'PLANNER_RESPONSE':
                    raise ValueError(f'{path}:{line_number}: missing created_at on PLANNER_RESPONSE')
                continue
            ts = stamp(raw_ts)
            if ts > asof:
                continue
            if typ == 'USER_INPUT':
                finish()
                turn_start = ts
                user_activity[cid].append(ts)
                last_subagent_req = None
            elif typ == 'SYSTEM_MESSAGE':
                turn_start = turn_start or ts
            elif typ == 'GENERIC':
                match = _SUBAGENT_CREATED_RE.search(entry.get('content') or '')
                if match:
                    child_cid = match.group(1)
                    if child_cid != cid:
                        _record_parent(transcript_parents, child_cid, cid)
                        if last_subagent_req:
                            agent_links[child_cid].append((cid, *last_subagent_req))
            elif typ == 'PLANNER_RESPONSE':
                rid = f'{cid}:{line_number}'
                usage = {
                    k: _token_count(entry, k, path, line_number)
                    for k in ('input_tokens', 'cache_read_tokens', 'output_tokens')
                }
                tool_calls = entry.get('tool_calls') or []
                has_invoke = False
                for tc in tool_calls:
                    name = tc.get('name', '')
                    args = tc.get('args') or {}
                    if name == 'invoke_subagent':
                        has_invoke = True
                    elif name == 'send_message':
                        recipient = _decode_arg(args.get('Recipient'))
                        if recipient and recipient != cid:
                            agent_links[recipient].append((cid, ts, rid))
                    elif name == 'run_command':
                        cmd = _decode_arg(args.get('CommandLine'))
                        for title in title_call(cmd):
                            tool_titles[cid].append((ts, title))
                req = {
                    'id': rid,
                    'cid': cid,
                    'ts': ts,
                    'model': entry.get('model') or '<unknown>',
                    'usage': usage,
                    'source': str(path),
                }
                requests.append(req)
                pending.append(req)
                turn_start = turn_start or ts
                last_subagent_req = (ts, rid) if has_invoke else None
                f = footer(entry.get('content') or '')
                if not tool_calls or f is not None:
                    finish(f, ts)
        finish()

    summary_parents = {cid: s.get('parent_conversation_id', '') for cid, s in summaries.items()}
    parent_for = _merge_parents((summary_parents, table_parents, transcript_parents))

    def is_subagent_conv(cid):
        return cid in parent_for or ((summaries.get(cid) or {}).get('nesting_depth') or 0) > 0

    def root_for(cid):
        cur = cid
        seen = set()
        while cur in parent_for:
            if cur in seen:
                raise ValueError('Cyclic parent lineage')
            seen.add(cur)
            cur = parent_for[cur]
        return cur

    subagent_transcripts = sum(1 for p in paths if is_subagent_conv(p.parts[-4]))

    def turn_state(idx):
        turn = turns[idx]
        if turn['footer']:
            return turn['footer'], 'own_footer'
        cid = turn['cid']
        parent_cid = parent_for.get(cid)
        if not parent_cid:
            return 'none', 'no_footer'
        # Prefer explicit invoke_subagent or send_message invocations from this conversation's parent.
        explicit = [(ts, request_turn[rid]) for sender, ts, rid in agent_links.get(cid, ())
                    if sender == parent_cid and ts <= turn['start'] and rid in request_turn]
        if explicit:
            pidx = max(explicit)[1]
        else:
            candidates = [i for i in turns_by_conv.get(parent_cid, ()) if turns[i]['start'] <= turn['start']]
            enclosing = [i for i in candidates if turns[i]['end'] >= turn['start']]
            if not (enclosing or candidates):
                return 'none', 'no_footer'
            pidx = max(enclosing or candidates, key=lambda i: (turns[i]['start'], i))
        state, _ = turn_state(pidx)
        return (state, 'parent_footer') if state != 'none' else ('none', 'no_footer')

    def session_title(sid):
        tools = sorted(tool_titles.get(sid, ()), key=lambda item: item[0])
        gears = [title for _, title in tools if '⚙' in title]
        if gears:
            return gears[0], 'first_gear'
        stored = pbtxt_title(root / 'annotations' / f'{sid}.pbtxt') or (summaries.get(sid) or {}).get('title') or ''
        if '⚙' in stored:
            return stored, 'first_gear_metadata'
        tool_set = {title for _, title in tools}
        if stored and stored not in tool_set:
            return stored, 'original_assigned_title'
        if tools:
            return tools[-1][1], 'last_tool_title'
        return sid, 'original_assigned_title'

    normalized = []
    for req in requests:
        if not start <= req['ts'] < end or not has_usage(req['usage']):
            continue
        root_sid = root_for(req['cid'])
        turn_idx = request_turn[req['id']]
        state, source = turn_state(turn_idx)
        normalized.append({
            'response_id': req['id'],
            'session_id': root_sid,
            'timestamp': req['ts'],
            'model': req['model'],
            'usage': req['usage'],
            'footer': state,
            'footer_source': source,
            'subagent': is_subagent_conv(req['cid']),
            'source': req['source'],
            'turn_id': str(turn_idx),
            'tier': 'default',
        })

    active = {r['session_id'] for r in normalized}
    active |= {
        cid for cid, times in user_activity.items()
        if not is_subagent_conv(cid) and any(start <= ts < end for ts in times)
    }
    names = {sid: session_title(sid) for sid in active}
    diagnostics = {'transcripts': len(paths), 'subagent_transcripts': subagent_transcripts}
    return normalized, names, diagnostics
