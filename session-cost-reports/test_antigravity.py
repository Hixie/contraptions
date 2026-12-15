"""Tests for Antigravity transcript reading, subagents, titles, and CLI options."""
import csv
import json
from pathlib import Path
import sqlite3
import tempfile
import unittest
from unittest.mock import patch
from zoneinfo import ZoneInfo

import antigravity_reader
import session_cost_reports
from reporting import WEEK, price
from test_reports import RATES, stamp

ROOT = '11111111-1111-1111-1111-111111111111'
CHILD = '22222222-2222-2222-2222-222222222222'
GRANDCHILD = '33333333-3333-3333-3333-333333333333'
IDLE_ROOT = '44444444-4444-4444-4444-444444444444'


def write_transcript(root, cid, entries):
    path = root / 'brain' / cid / '.system_generated/logs/transcript.jsonl'
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(''.join(json.dumps(e) + '\n' for e in entries))
    return path


def create_db(root, summaries=(), parents=()):
    db = sqlite3.connect(root / 'conversation_summaries.db')
    db.execute(
        'CREATE TABLE conversation_summaries ('
        'conversation_id TEXT PRIMARY KEY, '
        'title TEXT NOT NULL DEFAULT "", '
        'parent_conversation_id TEXT NOT NULL DEFAULT "", '
        'nesting_depth INTEGER NOT NULL DEFAULT 0)'
    )
    db.execute(
        'CREATE TABLE conversation_parents ('
        'conversation_id TEXT PRIMARY KEY, '
        'parent_id TEXT NOT NULL)'
    )
    for row in summaries:
        db.execute(
            'INSERT INTO conversation_summaries VALUES (?, ?, ?, ?)',
            row,
        )
    for row in parents:
        db.execute('INSERT INTO conversation_parents VALUES (?, ?)', row)
    db.commit()
    db.close()


def planner(ts, model='gemini-4-neon', inp=1000, cache=5000, out=200,
            content='', tool_calls=None, step=1):
    entry = {
        'step_index': step,
        'source': 'MODEL',
        'type': 'PLANNER_RESPONSE',
        'status': 'DONE',
        'created_at': ts,
        'model': model,
        'input_tokens': inp,
        'cache_read_tokens': cache,
        'output_tokens': out,
        'content': content,
    }
    if tool_calls is not None:
        entry['tool_calls'] = tool_calls
    return entry


def user_input(ts, content='Hello', step=0):
    return {
        'step_index': step,
        'source': 'USER',
        'type': 'USER_INPUT',
        'status': 'DONE',
        'created_at': ts,
        'content': content,
    }


def generic(ts, content, step=2):
    return {
        'step_index': step,
        'source': 'SYSTEM',
        'type': 'GENERIC',
        'status': 'DONE',
        'created_at': ts,
        'content': content,
    }


class AntigravityReader(unittest.TestCase):
    def test_additive_pricing_supports_cache_exceeding_uncached_input(self):
        rec = {
            'response_id': 'r1',
            'model': 'gemini-4-neon',
            'usage': {'input_tokens': 10_000, 'cache_read_tokens': 900_000, 'output_tokens': 20_000},
        }
        # 10k * $3/1M + 900k * $0.15/1M + 20k * $15/1M = 0.03 + 0.135 + 0.30 = 0.465
        self.assertAlmostEqual(price('antigravity', rec, RATES), 0.465)

        carbon = {
            'response_id': 'r2',
            'model': 'gemini-4-carbon',
            'usage': {'input_tokens': 1_000_000, 'cache_read_tokens': 1_000_000, 'output_tokens': 1_000_000},
        }
        self.assertAlmostEqual(price('antigravity', carbon, RATES), 4 + 0.2 + 20)

        hydrogen = {
            'response_id': 'r3',
            'model': 'gemini-4-hydrogen',
            'usage': {'input_tokens': 1_000_000, 'cache_read_tokens': 1_000_000, 'output_tokens': 1_000_000},
        }
        self.assertAlmostEqual(price('antigravity', hydrogen, RATES), 1.5 + 0.075 + 7.5)
        for base in ('gemini-4-carbon', 'gemini-4-neon', 'gemini-4-hydrogen'):
            base_cost = price('antigravity', {**rec, 'model': base}, RATES)
            for suffix in ('-low', '-medium', '-high', '-xhigh', '-tiered',
                           '-tiered-low', '-tiered-medium', '-tiered-high', '-tiered-xhigh'):
                with self.subTest(model=base + suffix):
                    self.assertAlmostEqual(price('antigravity', {**rec, 'model': base + suffix}, RATES), base_cost)
        for unpriced in ('gemini-4-unpriced-model', 'gemini-4-neon-ultra', 'gemini-4-unknown-high'):
            with self.subTest(model=unpriced):
                self.assertIsNone(price('antigravity', {**rec, 'model': unpriced}, RATES))
        with self.assertRaisesRegex(ValueError, 'negative Antigravity token count'):
            price('antigravity', {**hydrogen, 'usage': {'input_tokens': -1}}, RATES)

    def test_boundaries_rollups_resumed_subagent_footers_and_titles(self):
        start = stamp('2026-12-14T10:00:00Z')
        end = stamp('2026-12-14T12:00:00Z')
        asof = stamp('2026-12-14T13:00:00Z')
        with tempfile.TemporaryDirectory() as tmp:
            ag = Path(tmp)
            (ag / 'annotations').mkdir()
            (ag / 'annotations' / f'{ROOT}.pbtxt').write_text('title:"🧱 Final Root Title"\n')
            create_db(
                ag,
                summaries=[
                    (ROOT, '🧱 Final Root Title', '', 0),
                    (CHILD, '', ROOT, 1),
                    (GRANDCHILD, '', CHILD, 2),
                ],
            )
            write_transcript(ag, ROOT, [
                user_input('2026-12-14T09:59:59Z'),
                planner('2026-12-14T09:59:59.999Z', content='Before\n🧱 0x0115'),
                user_input('2026-12-14T10:00:00Z'),
                planner('2026-12-14T10:00:00Z', tool_calls=[
                    {'name': 'run_command', 'args': {'CommandLine': json.dumps('~/bin/antigravity-session title "⚙️ First Gear Title"')}},
                    {'name': 'run_command', 'args': {'CommandLine': json.dumps('python3 -c \'print("antigravity-session title \\"Fake\\"")\'')}},
                    {'name': 'invoke_subagent', 'args': {'Role': '"Researcher"'}},
                ]),
                generic('2026-12-14T10:00:05Z', f'Created the following subagent:\n{{\n  "conversationId": "{CHILD}"\n}}'),
                {'step_index': 3, 'type': 'SYSTEM_MESSAGE', 'created_at': '2026-12-14T10:02:00Z', 'content': 'Task update'},
                planner('2026-12-14T10:05:00.250Z', content='Turn 1 done\n🔍 0x0115¹²'),
                user_input('2026-12-14T10:10:00Z'),
                planner('2026-12-14T10:10:05Z', tool_calls=[
                    {'name': 'send_message', 'args': {'Recipient': json.dumps(CHILD), 'Message': '"Follow up"'}},
                ]),
                planner('2026-12-14T10:15:00Z', content='Turn 2 done\n🧱 0x0115¹²'),
                # At end (excluded) and after asof (must not affect turn or title)
                planner('2026-12-14T12:00:00Z', content='At end\n🟠 0x0115'),
                planner('2026-12-14T13:30:00Z', tool_calls=[
                    {'name': 'run_command', 'args': {'CommandLine': '"~/bin/antigravity-session title \\"⚙️ Future\\""'}},
                ], content='Future\n🐤 0x0115'),
            ])
            write_transcript(ag, CHILD, [
                {'step_index': 0, 'type': 'SYSTEM_MESSAGE', 'created_at': '2026-12-14T10:00:05Z', 'content': 'Brief 1'},
                planner('2026-12-14T10:01:00Z', model='gemini-4-hydrogen', tool_calls=[
                    {'name': 'invoke_subagent', 'args': {}},
                ]),
                generic('2026-12-14T10:01:02Z', f'Created the following subagent:\n{{\n  "conversationId": "{GRANDCHILD}"\n}}'),
                planner('2026-12-14T10:03:00Z', model='gemini-4-hydrogen', content='Subagent first report sent.'),
                {'step_index': 4, 'type': 'SYSTEM_MESSAGE', 'created_at': '2026-12-14T10:10:06Z', 'content': 'Follow up'},
                planner('2026-12-14T10:12:00Z', model='gemini-4-hydrogen', content='Subagent second report sent.'),
            ])
            write_transcript(ag, GRANDCHILD, [
                {'step_index': 0, 'type': 'SYSTEM_MESSAGE', 'created_at': '2026-12-14T10:01:02Z', 'content': 'Deep task'},
                planner('2026-12-14T10:01:30Z', model='gemini-4-carbon', content='Deep done\n🐤 0x0115'),
                planner('2026-12-14T10:02:00Z', model='gemini-4-carbon', content='No own footer here'),
            ])
            # Root with USER_INPUT in window but zero PLANNER_RESPONSEs
            write_transcript(ag, IDLE_ROOT, [
                user_input('2026-12-14T11:00:00Z'),
            ])

            records, names, diagnostics = antigravity_reader.read(ag, start, end, asof)

        self.assertEqual(names[ROOT], ('⚙️ First Gear Title', 'first_gear'))
        self.assertEqual(names[IDLE_ROOT], (IDLE_ROOT, 'original_assigned_title'))
        self.assertNotIn(CHILD, names)
        self.assertNotIn(GRANDCHILD, names)
        self.assertEqual(diagnostics, {'transcripts': 4, 'subagent_transcripts': 2})

        by_id = {r['response_id']: r for r in records}
        # 4 root + 3 child + 2 grandchild = 9 records in [start, end)
        self.assertEqual(len(by_id), 9)
        self.assertTrue(all(r['session_id'] == ROOT for r in records))
        self.assertEqual(by_id[f'{ROOT}:7']['footer'], '🔍')
        self.assertEqual(by_id[f'{ROOT}:7']['footer_source'], 'own_footer')
        self.assertFalse(by_id[f'{ROOT}:7']['subagent'])
        self.assertEqual(by_id[f'{CHILD}:2']['footer'], '🔍')
        self.assertEqual(by_id[f'{CHILD}:2']['footer_source'], 'parent_footer')
        self.assertTrue(by_id[f'{CHILD}:2']['subagent'])
        self.assertEqual(by_id[f'{CHILD}:6']['footer'], '🧱')
        self.assertEqual(by_id[f'{CHILD}:6']['footer_source'], 'parent_footer')
        # Grandchild turn 1 had own footer 🐤; turn 2 had no footer and inherited child to root 🔍
        self.assertEqual(by_id[f'{GRANDCHILD}:2']['footer'], '🐤')
        self.assertEqual(by_id[f'{GRANDCHILD}:2']['footer_source'], 'own_footer')
        self.assertEqual(by_id[f'{GRANDCHILD}:3']['footer'], '🔍')
        self.assertEqual(by_id[f'{GRANDCHILD}:3']['footer_source'], 'parent_footer')

    def test_conversation_parents_table_and_transcript_only_fallback(self):
        start = stamp('2026-12-14T10:00:00Z')
        end = stamp('2026-12-14T11:00:00Z')
        with tempfile.TemporaryDirectory() as tmp:
            ag = Path(tmp)
            # Only conversation_parents table + pbtxt octal UTF-8 escape for ⚙️ (E2 9A 99 EF B8 8F)
            (ag / 'annotations').mkdir()
            (ag / 'annotations' / f'{ROOT}.pbtxt').write_text(
                'title:"\\342\\232\\231\\357\\270\\217 Octal \\"Quoted\\" Title"\n'
            )
            create_db(ag, summaries=[], parents=[(CHILD, ROOT)])
            write_transcript(ag, ROOT, [
                user_input('2026-12-14T10:00:00Z'),
                planner('2026-12-14T10:05:00Z', content='Done\n🧱 0x0115'),
            ])
            write_transcript(ag, CHILD, [
                {'step_index': 0, 'type': 'SYSTEM_MESSAGE', 'created_at': '2026-12-14T10:01:00Z', 'content': 'Task'},
                planner('2026-12-14T10:02:00Z', content='Subagent done'),
            ])
            records, names, _ = antigravity_reader.read(ag, start, end, end)

        self.assertEqual(names[ROOT], ('⚙️ Octal "Quoted" Title', 'first_gear_metadata'))
        self.assertEqual(len(records), 2)
        self.assertEqual({r['session_id'] for r in records}, {ROOT})
        child_rec = next(r for r in records if r['subagent'])
        self.assertEqual((child_rec['footer'], child_rec['footer_source']), ('🧱', 'parent_footer'))

    def test_transcript_without_database_and_tool_title_parsing(self):
        self.assertEqual(
            antigravity_reader.title_call(
                'FOO=#bar ~/bin/antigravity-session title --no-sort --groups-file /tmp/g.json "🧱 Build" && echo ok'
            ),
            ['🧱 Build'],
        )
        self.assertEqual(
            antigravity_reader.title_call('echo hi\n~/bin/antigravity-session title "🧱 Line 2"'),
            ['🧱 Line 2'],
        )
        self.assertEqual(
            antigravity_reader.title_call('(~/bin/antigravity-session title "🧱 Subshell") &'),
            ['🧱 Subshell'],
        )
        self.assertEqual(
            antigravity_reader.title_call('/Users/ianh/bin/antigravity-session title -- "-Leading Dash"'),
            ['-Leading Dash'],
        )
        self.assertEqual(antigravity_reader.title_call('~/bin/antigravity-session title ""'), [])
        self.assertEqual(antigravity_reader.title_call('~/bin/antigravity-session title --'), [])
        self.assertEqual(antigravity_reader.title_call('~/bin/antigravity-session title >/dev/null "🧱 Redirected"'), ['🧱 Redirected'])
        self.assertEqual(antigravity_reader.title_call('ls -la'), [])
        self.assertEqual(antigravity_reader.title_call('~/bin/antigravity-session start --title "Other"'), [])
        self.assertEqual(antigravity_reader.title_call('~/bin/antigravity-session title "unclosed'), [])
        self.assertEqual(
            antigravity_reader.title_call('~/bin/antigravity-session title --unterminated'),
            [],
        )

        start = stamp('2026-12-14T10:00:00Z')
        end = stamp('2026-12-14T11:00:00Z')
        with tempfile.TemporaryDirectory() as tmp:
            ag = Path(tmp)
            (ag / 'annotations').mkdir()
            (ag / 'annotations' / f'{ROOT}.pbtxt').write_text('title:"🧱 Tool Only"\n')
            write_transcript(ag, ROOT, [
                user_input('2026-12-14T10:00:00Z'),
                planner('2026-12-14T10:01:00Z', tool_calls=[
                    {'name': 'run_command', 'args': {'CommandLine': 'antigravity-session title "🧱 Tool Only"'}},
                    {'name': 'invoke_subagent', 'args': {}},
                ]),
                generic('2026-12-14T10:01:01Z', f'Created the following subagent:\n{{"conversationId": "{CHILD}"}}'),
                planner('2026-12-14T10:02:00Z', content='Plain reply'),
            ])
            write_transcript(ag, CHILD, [
                planner('2026-12-14T10:01:30Z', content='Child reply'),
            ])
            records, names, _ = antigravity_reader.read(ag, start, end, end)
        self.assertEqual(names[ROOT], ('🧱 Tool Only', 'last_tool_title'))
        self.assertEqual({r['session_id'] for r in records}, {ROOT})
        self.assertTrue(any(r['subagent'] for r in records))
        self.assertEqual({r['footer'] for r in records}, {'none'})

    def test_pbtxt_edge_cases_and_invalid_utf8(self):
        with tempfile.TemporaryDirectory() as tmp:
            p = Path(tmp) / 'note.pbtxt'
            p.write_text(
                '# title: "commented"\n'
                '# {\n'
                'other:"title:\\"not this\\""\n'
                'nested { title: "nested" }\n'
                'angle < title: "angled" >\n'
                'title: ""\n'
                'title: "\\u2699\\U0000fe0f \\t\\\\" "\\342\\232\\231 Adjacent " \'String\\x21\\n\'\n'
                'block { ok: true }\n'
                'title: "Ignored Second"\n'
            )
            self.assertEqual(antigravity_reader.pbtxt_title(p), '⚙️ \t\\⚙ Adjacent String!\n')
            p.write_text('title: "First"\nother: "Ignored"\nblock { x: 1 }\ntitle: "Second"\n')
            self.assertEqual(antigravity_reader.pbtxt_title(p), 'First')
            p.write_text('title: ""\nblock { title: "x" }\ntitle: "Second"\n')
            self.assertEqual(antigravity_reader.pbtxt_title(p), 'Second')
            p.write_text('title: ""\n')
            self.assertIsNone(antigravity_reader.pbtxt_title(p))
            p.write_text('title: "unclosed\n')
            with self.assertRaisesRegex(ValueError, 'unclosed string'):
                antigravity_reader.pbtxt_title(p)
            p.write_text('title: "First"\nblock {\n')
            with self.assertRaisesRegex(ValueError, 'unclosed delimiter'):
                antigravity_reader.pbtxt_title(p)
            p.write_text('}\n')
            with self.assertRaisesRegex(ValueError, 'unmatched closing delimiter'):
                antigravity_reader.pbtxt_title(p)
            p.write_text('nested < }\n')
            with self.assertRaisesRegex(ValueError, 'unmatched closing delimiter'):
                antigravity_reader.pbtxt_title(p)
            p.write_text('nested {\n')
            with self.assertRaisesRegex(ValueError, 'unclosed delimiter'):
                antigravity_reader.pbtxt_title(p)
            p.write_text('title: "\\400"\n')
            with self.assertRaises(ValueError):
                antigravity_reader.pbtxt_title(p)
            p.write_text('title: "\\q"\n')
            with self.assertRaisesRegex(ValueError, 'invalid pbtxt escape'):
                antigravity_reader.pbtxt_title(p)
            p.write_bytes(b'title: "\xff"\n')
            with self.assertRaises(UnicodeDecodeError):
                antigravity_reader.pbtxt_title(p)

    def test_send_message_pollution_zero_usage_links_and_same_second_ties(self):
        start = stamp('2026-12-14T10:00:00Z')
        end = stamp('2026-12-14T11:00:00Z')
        peer = '55555555-5555-5555-5555-555555555555'
        with tempfile.TemporaryDirectory() as tmp:
            ag = Path(tmp)
            create_db(ag, summaries=[
                (ROOT, 'Root', '', 0),
                (CHILD, '', ROOT, 1),
                (GRANDCHILD, '', CHILD, 2),
                (peer, '', ROOT, 1),
            ])
            write_transcript(ag, ROOT, [
                user_input('2026-12-14T10:00:00Z'),
                planner('2026-12-14T10:00:01Z', inp=0, cache=0, out=0, tool_calls=[
                    {'name': 'invoke_subagent', 'args': {}},
                ]),
                generic('2026-12-14T10:00:02Z', f'Created the following subagent:\n{{"conversationId": "{CHILD}"}}'),
                planner('2026-12-14T10:02:00Z', content='Turn 1\n🔍 0x0115'),
                user_input('2026-12-14T10:03:00Z'),
                # Two invocations in the same second: first is superseded by second turn.
                planner('2026-12-14T10:03:05Z', tool_calls=[
                    {'name': 'send_message', 'args': {'Recipient': peer}},
                ]),
                planner('2026-12-14T10:03:05Z', content='Turn 2\n🐤 0x0115'),
                user_input('2026-12-14T10:03:05Z'),
                planner('2026-12-14T10:03:05Z', tool_calls=[
                    {'name': 'send_message', 'args': {'Recipient': peer}},
                ]),
                planner('2026-12-14T10:04:00Z', content='Turn 3\n🧱 0x0115'),
            ])
            write_transcript(ag, CHILD, [
                planner('2026-12-14T10:00:10Z', tool_calls=[
                    {'name': 'invoke_subagent', 'args': {}},
                ]),
                generic('2026-12-14T10:00:11Z', f'Created the following subagent:\n{{"conversationId": "{GRANDCHILD}"}}'),
                # Grandchild replies to CHILD via send_message before CHILD's next turn.
                planner('2026-12-14T10:01:00Z', content='Child reply'),
            ])
            write_transcript(ag, GRANDCHILD, [
                planner('2026-12-14T10:00:20Z', tool_calls=[
                    {'name': 'send_message', 'args': {'Recipient': CHILD}},
                ]),
                planner('2026-12-14T10:00:30Z', content='Grandchild done\n🟠 0x0115'),
            ])
            write_transcript(ag, peer, [
                planner('2026-12-14T10:03:10Z', content='Peer reply'),
            ])
            records, _, _ = antigravity_reader.read(ag, start, end, end)

        by_id = {r['response_id']: r for r in records}
        # Zero-usage planner entry excluded from emitted records, yet its link still propagated 🔍 to CHILD.
        self.assertNotIn(f'{ROOT}:2', by_id)
        self.assertEqual(by_id[f'{CHILD}:3']['footer'], '🔍')
        # Same-second tie picked Turn 3 (🧱) rather than Turn 2 (🐤) for peer.
        self.assertEqual(by_id[f'{peer}:1']['footer'], '🧱')

    def test_unclosed_tool_turn_nesting_depth_only_and_validation_errors(self):
        start = stamp('2026-12-14T10:00:00Z')
        end = stamp('2026-12-14T11:00:00Z')
        peer = '55555555-5555-5555-5555-555555555555'
        with tempfile.TemporaryDirectory() as tmp:
            ag = Path(tmp)
            create_db(ag, summaries=[(CHILD, 'Orphan Sub', '', 1)])
            write_transcript(ag, ROOT, [
                user_input('2026-12-14T09:00:00Z'),
                user_input('2026-12-14T10:00:00Z'),
                planner('2026-12-14T10:01:00Z', tool_calls=[{'name': 'read_file', 'args': {}}]),
                user_input('2026-12-14T10:02:00Z'),
                planner('2026-12-14T10:03:00Z', content='Next turn\n🧱 0x0115'),
                planner('2026-12-14T10:04:00Z', tool_calls=[
                    {'name': 'invoke_subagent', 'args': {}},
                ]),
                generic('2026-12-14T10:04:01Z', f'Created the following subagent:\n{{"conversationId": "{ROOT}"}}'),
                generic('2026-12-14T10:04:02Z', f'Created the following subagent:\n{{"conversationId": "{peer}"}}'),
                planner('2026-12-14T10:05:00Z', content='Turn without footer'),
            ])
            write_transcript(ag, CHILD, [
                planner('2026-12-14T10:01:30Z', content='Subagent without parent'),
            ])
            write_transcript(ag, peer, [
                planner('2026-12-14T10:04:30Z', content='Peer invoked from unfootered turn'),
            ])
            records, names, _ = antigravity_reader.read(ag, start, end, end)
        by_id = {r['response_id']: r for r in records}
        # Unclosed turn before USER_INPUT did not inherit Turn 2's footer.
        self.assertEqual(by_id[f'{ROOT}:3']['footer'], 'none')
        self.assertEqual(by_id[f'{ROOT}:5']['footer'], '🧱')
        # Explicit unfootered parent turn does not fall back to an earlier footer (🧱).
        self.assertEqual((by_id[f'{peer}:1']['footer'], by_id[f'{peer}:1']['footer_source']), ('none', 'no_footer'))
        # Self-referential subagent link did not turn ROOT into a subagent.
        self.assertFalse(by_id[f'{ROOT}:5']['subagent'])
        # nesting_depth > 0 marks subagent even without parent_conversation_id.
        self.assertTrue(by_id[f'{CHILD}:1']['subagent'])
        self.assertEqual(names[CHILD], ('Orphan Sub', 'original_assigned_title'))

        with tempfile.TemporaryDirectory() as tmp:
            ag = Path(tmp)
            for bad_entry in (
                {'type': 'PLANNER_RESPONSE', 'model': 'gemini-4-neon'},
                planner('2026-12-14T10:01:00Z', inp=-5),
                planner('2026-12-14T10:01:00Z', cache=-1),
                planner('2026-12-14T10:01:00Z', out=-1),
                planner('2026-12-14T10:01:00Z', inp='bad'),
                planner('2026-12-14T10:01:00Z', inp=''),
                planner('2026-12-14T10:01:00Z', inp=[]),
                planner('2026-12-14T10:01:00Z', inp=True),
                planner('2026-12-14T10:01:00Z', inp=False),
                planner('2026-12-14T10:01:00Z', inp=float('nan')),
                planner('2026-12-14T10:01:00Z', inp=float('inf')),
            ):
                write_transcript(ag, ROOT, [bad_entry])
                with self.assertRaises(ValueError):
                    antigravity_reader.read(ag, start, end, end)
            for bad_arg in (123, ['echo'], {'k': 'v'}):
                write_transcript(ag, ROOT, [planner('2026-12-14T10:01:00Z', tool_calls=[
                    {'name': 'run_command', 'args': {'CommandLine': bad_arg}},
                ])])
                with self.assertRaisesRegex(ValueError, 'expected string tool argument'):
                    antigravity_reader.read(ag, start, end, end)
            # Null tool args, omitted token counts, and non-PLANNER entries without created_at are tolerated.
            write_transcript(ag, ROOT, [
                {'type': 'GENERIC', 'content': 'no timestamp'},
                {'type': 'PLANNER_RESPONSE', 'created_at': '2026-12-14T10:01:00Z', 'model': 'gemini-4-neon',
                 'input_tokens': 10, 'tool_calls': [
                     {'name': 'run_command', 'args': {}},
                     {'name': 'run_command', 'args': {'CommandLine': 'ls -la'}},
                     {'name': 'run_command', 'args': {'CommandLine': '"antigravity-session" title "⚙️ Raw"'}},
                 ]},
            ])
            raw_recs, raw_names, _ = antigravity_reader.read(ag, start, end, end)
            self.assertEqual(raw_recs[0]['usage'], {'input_tokens': 10, 'cache_read_tokens': 0, 'output_tokens': 0})
            self.assertEqual(raw_names[ROOT], ('⚙️ Raw', 'first_gear'))

        with tempfile.TemporaryDirectory() as tmp:
            ag = Path(tmp)
            create_db(ag, summaries=[(CHILD, '', ROOT, 1)], parents=[(CHILD, IDLE_ROOT)])
            write_transcript(ag, CHILD, [planner('2026-12-14T10:01:00Z')])
            with self.assertRaisesRegex(ValueError, 'conflicting parent lineage'):
                antigravity_reader.read(ag, start, end, end)

        with tempfile.TemporaryDirectory() as tmp:
            ag = Path(tmp)
            write_transcript(ag, ROOT, [
                generic('2026-12-14T10:00:00Z', f'Created the following subagent:\n{{"conversationId": "{CHILD}"}}'),
            ])
            write_transcript(ag, IDLE_ROOT, [
                generic('2026-12-14T10:00:00Z', f'Created the following subagent:\n{{"conversationId": "{CHILD}"}}'),
            ])
            write_transcript(ag, CHILD, [planner('2026-12-14T10:01:00Z')])
            with self.assertRaisesRegex(ValueError, 'conflicting parent lineage'):
                antigravity_reader.read(ag, start, end, end)

    def test_cyclic_parent_lineage_fails_loudly(self):
        start = stamp('2026-12-14T10:00:00Z')
        end = stamp('2026-12-14T11:00:00Z')
        with tempfile.TemporaryDirectory() as tmp:
            ag = Path(tmp)
            create_db(ag, summaries=[(ROOT, 'A', CHILD, 1), (CHILD, 'B', ROOT, 1)])
            write_transcript(ag, ROOT, [planner('2026-12-14T10:05:00Z', content='Loop')])
            with self.assertRaisesRegex(ValueError, 'Cyclic parent lineage'):
                antigravity_reader.read(ag, start, end, end)

    def test_missing_brain_raises_and_incomplete_tail_ignored(self):
        start = stamp('2026-12-14T10:00:00Z')
        end = stamp('2026-12-14T11:00:00Z')
        with tempfile.TemporaryDirectory() as tmp:
            ag = Path(tmp)
            with self.assertRaisesRegex(ValueError, 'no Antigravity session files'):
                antigravity_reader.read(ag, start, end, end)
            p = write_transcript(ag, ROOT, [planner('2026-12-14T10:05:00Z', content='Ok\n🧱 0x0115')])
            p.write_text(p.read_text() + '{"unfinished":')
            records, _, _ = antigravity_reader.read(ag, start, end, end)
            self.assertEqual(len(records), 1)
            p.write_text('{bad json}\n')
            with self.assertRaisesRegex(ValueError, 'invalid JSON'):
                antigravity_reader.read(ag, start, end, end)


class AntigravityCLIAndPricing(unittest.TestCase):
    def _setup_antigravity(self, base, entries, title='Sample Antigravity'):
        ag = base / '.gemini/antigravity'
        (ag / 'annotations').mkdir(parents=True)
        (ag / 'annotations' / f'{ROOT}.pbtxt').write_text(f'title:"{title}"\n')
        write_transcript(ag, ROOT, entries)
        return ag

    def test_default_both_ignores_antigravity_absence_of_resets(self):
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            obs_start = stamp('2026-12-01T10:00:00Z')
            with patch('session_cost_reports.claude_logs', return_value=(
                     [{'service': 'claude', 'observed': obs_start,
                       'reset': obs_start + WEEK, 'duration': WEEK,
                       'kind': 'weekly limit deadline'}],
                     [], [])), \
                 patch('session_cost_reports.claude_reader.read', return_value=([], {ROOT: ('Claude', 'first_gear')}, {})), \
                 patch('session_cost_reports.claude_context.attribute', return_value={}), \
                 patch('session_cost_reports.scan_codex', return_value=(
                     {'metadata': [], 'files': []},
                     [{'service': 'codex', 'observed': obs_start,
                       'reset': obs_start + WEEK, 'duration': WEEK,
                       'kind': 'codex secondary'}],
                     {}, {})), \
                 patch('session_cost_reports.codex_reader.read', return_value=([], {ROOT: ('Codex', 'first_gear')}, {})), \
                 patch('builtins.print'):
                status = session_cost_reports.main([
                    '--home', str(base),
                    '--output', str(base / 'reports'),
                    '--as-of', '2026-12-10T00:00:00Z',
                    '--timezone', 'UTC',
                ])
            manifest = json.loads((base / 'reports/latest.json').read_text())
        self.assertEqual(status, 0)
        self.assertEqual(manifest['errors'], [])
        self.assertEqual({r['service'] for r in manifest['reports']}, {'claude', 'codex'})

    def test_antigravity_without_explicit_window_fails_cleanly(self):
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            self._setup_antigravity(base, [planner('2026-12-14T10:05:00Z')])
            with patch('builtins.print'), patch('sys.stderr'):
                status = session_cost_reports.main([
                    '--service', 'antigravity', '--home', str(base),
                    '--output', str(base / 'reports'),
                    '--as-of', '2026-12-14T12:00:00Z', '--timezone', 'UTC',
                ])
            manifest = json.loads((base / 'reports/latest.json').read_text())
        self.assertEqual(status, 1)
        self.assertEqual(manifest['reports'], [])
        self.assertIn('--antigravity-window START END', manifest['errors'][0])

        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            self._setup_antigravity(base, [planner('2026-12-14T10:05:00Z')])
            with patch('builtins.print') as output_lines, patch('sys.stderr'):
                status = session_cost_reports.main([
                    '--service', 'antigravity', '--print-windows', '--home', str(base),
                    '--output', str(base / 'reports'),
                    '--as-of', '2026-12-14T12:00:00Z', '--timezone', 'UTC',
                ])
            rendered = '\n'.join(str(call.args[0]) for call in output_lines.call_args_list)
            self.assertEqual(status, 1)
            self.assertIn('antigravity detected quota windows:\n  none', rendered)

        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            self._setup_antigravity(base, [planner('2026-12-14T10:05:00Z')])
            with patch('builtins.print'), patch('sys.stderr'):
                bad = session_cost_reports.main([
                    '--service', 'antigravity', '--home', str(base),
                    '--antigravity-window', '2026-12-14T12:00:00Z', '2026-12-14T11:00:00Z',
                    '--output', str(base / 'reports'),
                    '--as-of', '2026-12-14T12:00:00Z', '--timezone', 'UTC',
                ])
                after_asof = session_cost_reports.main([
                    '--service', 'antigravity', '--home', str(base),
                    '--antigravity-window', '2026-12-14T10:00:00Z', '2026-12-14T13:00:00Z',
                    '--output', str(base / 'reports'),
                    '--as-of', '2026-12-14T12:00:00Z', '--timezone', 'UTC',
                ])
            bad_manifest = json.loads((base / 'reports/latest.json').read_text())
        self.assertEqual((bad, after_asof), (1, 1))
        self.assertIn('START < END <= as-of time', bad_manifest['errors'][0])

    def test_print_windows_antigravity_explicit_and_missing(self):
        with tempfile.TemporaryDirectory() as tmp:
            output = Path(tmp) / 'reports'
            with patch('builtins.print') as output_lines:
                status = session_cost_reports.main([
                    '--service', 'antigravity', '--print-windows',
                    '--antigravity-window', '2026-12-07T00:00:00Z', '2026-12-14T00:00:00Z',
                    '--as-of', '2026-12-14T12:00:00Z', '--timezone', 'UTC',
                    '--output', str(output),
                ])
            rendered = '\n'.join(str(call.args[0]) for call in output_lines.call_args_list)
            self.assertEqual(status, 0)
            self.assertIn('antigravity custom:', rendered)
            self.assertIn('specified:', rendered)
            self.assertFalse(output.exists())

        with patch('sys.stderr'), self.assertRaises(SystemExit) as err:
            session_cost_reports.main(['--window', 'last', '--antigravity-window', '2026-12-07', '2026-12-14'])
        self.assertEqual(err.exception.code, 2)

    def test_unpriced_antigravity_models_fail_unless_ignored(self):
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            ag = self._setup_antigravity(base, [
                planner('2026-12-14T10:01:00Z', model='gemini-4-unknown-a', inp=1200, cache=80_000, out=300, content='Work\n🧱 0x0115'),
                planner('2026-12-14T10:02:00Z', model='gemini-4-unknown-b', inp=800, cache=40_000, out=200, content='More\n🧱 0x0115'),
                planner('2026-12-14T10:03:00Z', model='gemini-4-neon-high', inp=1_000_000, cache=0, out=0, content='Priced\n🧱 0x0115'),
                planner('2026-12-14T10:04:00Z', model='gemini-4-hydrogen-tiered-high', inp=1_000_000, cache=0, out=0, content='Priced\n🧱 0x0115'),
            ])
            common = [
                '--service', 'antigravity', '--antigravity-home', str(ag),
                '--antigravity-window', '2026-12-14T10:00:00Z', '2026-12-14T11:00:00Z',
                '--as-of', '2026-12-14T12:00:00Z', '--timezone', 'UTC',
                '--output', str(base / 'reports'),
            ]
            with patch('builtins.print'), patch('sys.stderr'):
                fail_status = session_cost_reports.main(common)
            fail_manifest = json.loads((base / 'reports/latest.json').read_text())
            self.assertEqual(fail_status, 1)
            self.assertIn('gemini-4-unknown-a (1 requests)', fail_manifest['errors'][0])
            self.assertIn('gemini-4-unknown-b (1 requests)', fail_manifest['errors'][0])
            self.assertNotIn('gemini-4-neon-high', fail_manifest['errors'][0])
            self.assertNotIn('gemini-4-hydrogen-tiered-high', fail_manifest['errors'][0])

            with patch('builtins.print'):
                ok_status = session_cost_reports.main(common + ['--ignore-missing-prices'])
            manifest = json.loads((base / 'reports/latest.json').read_text())
            self.assertEqual(ok_status, 0)
            self.assertEqual(manifest['errors'], [])
            report_dir = Path(manifest['reports'][0]['path'])
            self.assertFalse((report_dir / 'breakdown.csv').exists())
            report = json.loads((report_dir / 'report.json').read_text())
            self.assertEqual(report['rates_checked'], '2026-12-14')
            self.assertEqual(report['price_source'], 'https://ai.google.dev/gemini-api/docs/pricing')
            self.assertAlmostEqual(report['summary']['window_total'], 4.5)
            self.assertEqual(report['summary']['priced_requests'], 2)
            self.assertEqual(report['summary']['unpriced_requests'], 2)
            self.assertEqual(report['summary']['unpriced_models'], {
                'gemini-4-unknown-a': 1,
                'gemini-4-unknown-b': 1,
            })
            session = report['sessions'][0]
            self.assertEqual(session['models'], {
                'gemini-4-neon-high': 3.0,
                'gemini-4-hydrogen-tiered-high': 1.5,
            })
            ledger = [json.loads(line) for line in (report_dir / 'requests.jsonl').read_text().splitlines()]
            self.assertEqual(
                [(r['model'], r['cost_usd']) for r in ledger],
                [('gemini-4-unknown-a', None), ('gemini-4-unknown-b', None),
                 ('gemini-4-neon-high', 3.0), ('gemini-4-hydrogen-tiered-high', 1.5)],
            )
            self.assertEqual(session['unpriced_tokens'], {
                'input_tokens': 2000,
                'cache_read_tokens': 120_000,
                'output_tokens': 500,
            })
            self.assertEqual(session['percent_of_total'], 100)
            html = (report_dir / 'index.html').read_text()
            self.assertIn('"service":"antigravity"', html)
            self.assertIn('antigravity: "Antigravity"', html)
            self.assertIn('Unpriced cache read tokens', html)
            with (report_dir / 'sessions.csv').open() as fp:
                row = next(csv.DictReader(fp))
            self.assertEqual(int(row['unpriced_requests']), 2)
            self.assertEqual(int(row['unpriced_input_tokens']), 2000)
            self.assertEqual(int(row['unpriced_cache_read_tokens']), 120_000)
            self.assertEqual(int(row['unpriced_output_tokens']), 500)

        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            ag = self._setup_antigravity(base, [
                planner('2026-12-14T10:03:00Z', model='gemini-4-neon-high', inp=1_000_000, cache=0, out=0, content='Priced\n🧱 0x0115'),
                planner('2026-12-14T10:04:00Z', model='gemini-4-hydrogen-tiered-high', inp=1_000_000, cache=0, out=0, content='Priced\n🧱 0x0115'),
            ])
            with patch('builtins.print'):
                aliased_status = session_cost_reports.main([
                    '--service', 'antigravity', '--antigravity-home', str(ag),
                    '--antigravity-window', '2026-12-14T10:00:00Z', '2026-12-14T11:00:00Z',
                    '--as-of', '2026-12-14T12:00:00Z', '--timezone', 'UTC',
                    '--output', str(base / 'reports'),
                ])
            aliased_manifest = json.loads((base / 'reports/latest.json').read_text())
            self.assertEqual((aliased_status, aliased_manifest['errors']), (0, []))
            self.assertAlmostEqual(aliased_manifest['reports'][0]['total'], 4.5)

    def test_priced_subagent_rollup_and_differing_assigned_title(self):
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            ag = self._setup_antigravity(base, [
                user_input('2026-12-14T10:00:00Z'),
                planner('2026-12-14T10:01:00Z', model='gemini-4-neon', inp=1_000_000, cache=0, out=0, tool_calls=[
                    {'name': 'run_command', 'args': {'CommandLine': '~/bin/antigravity-session title "🧱 Agent Title"'}},
                    {'name': 'invoke_subagent', 'args': {}},
                ]),
                generic('2026-12-14T10:01:01Z', f'Created the following subagent:\n{{"conversationId": "{CHILD}"}}'),
                planner('2026-12-14T10:02:00Z', model='gemini-4-neon', inp=0, cache=0, out=0, content='Done\n🧱 0x0115'),
            ], title='User Renamed Title')
            write_transcript(ag, CHILD, [
                planner('2026-12-14T10:01:30Z', model='gemini-4-hydrogen', inp=1_000_000, cache=0, out=0, content='Sub done'),
            ])
            with patch('builtins.print'):
                status = session_cost_reports.main([
                    '--service', 'antigravity', '--antigravity-home', str(ag),
                    '--antigravity-window', '2026-12-14T10:00:00Z', '2026-12-14T11:00:00Z',
                    '--output', str(base / 'reports'), '--as-of', '2026-12-14T12:00:00Z', '--timezone', 'UTC',
                ])
            manifest = json.loads((base / 'reports/latest.json').read_text())
            report = json.loads((Path(manifest['reports'][0]['path']) / 'report.json').read_text())
        self.assertEqual(status, 0)
        self.assertEqual(report['summary']['session_count'], 1)
        self.assertAlmostEqual(report['summary']['window_total'], 4.5)
        self.assertAlmostEqual(report['summary']['subagent_total'], 1.5)
        self.assertAlmostEqual(report['summary']['subagent_percent_of_total'], 100 / 3)
        session = report['sessions'][0]
        self.assertEqual((session['title'], session['title_rule']), ('User Renamed Title', 'original_assigned_title'))
        self.assertAlmostEqual(session['subagent_window'], 1.5)

    def test_db_only_multiturn_fallback_empty_db_tables_and_csv_cache_reads(self):
        start = stamp('2026-12-14T10:00:00Z')
        end = stamp('2026-12-14T11:00:00Z')
        with tempfile.TemporaryDirectory() as tmp:
            ag = Path(tmp)
            db = sqlite3.connect(ag / 'conversation_summaries.db')
            db.execute('CREATE TABLE other (id TEXT)')
            db.commit()
            db.close()
            write_transcript(ag, ROOT, [
                planner('2026-12-14T10:05:00Z', tool_calls=[{'name': 'read_file', 'args': {}}], content='Mid-tool\n🧱 0x0115'),
            ])
            records, names, _ = antigravity_reader.read(ag, start, end, end)
            self.assertEqual(records[0]['footer'], '🧱')
            self.assertEqual(names[ROOT], (ROOT, 'original_assigned_title'))

        with tempfile.TemporaryDirectory() as tmp:
            ag = Path(tmp)
            create_db(ag, summaries=[(ROOT, '⚙️ DB Gear', '', 0)], parents=[(CHILD, ROOT)])
            write_transcript(ag, ROOT, [
                user_input('2026-12-14T10:05:00Z'),
                planner('2026-12-14T10:06:00Z', content='Turn 1\n🧱 0x0115'),
                user_input('2026-12-14T10:10:00Z'),
                planner('2026-12-14T10:15:00Z', content='Turn 2\n🐤 0x0115'),
            ])
            write_transcript(ag, CHILD, [
                # Before any parent turn
                planner('2026-12-14T10:01:00Z', content='Early child'),
                # During Turn 2
                planner('2026-12-14T10:12:00Z', content='Enclosing child'),
            ])
            records, names, _ = antigravity_reader.read(ag, start, end, end)
        by_id = {r['response_id']: r for r in records}
        self.assertEqual(names[ROOT], ('⚙️ DB Gear', 'first_gear_metadata'))
        self.assertEqual((by_id[f'{CHILD}:1']['footer'], by_id[f'{CHILD}:1']['footer_source']), ('none', 'no_footer'))
        self.assertEqual((by_id[f'{CHILD}:2']['footer'], by_id[f'{CHILD}:2']['footer_source']), ('🐤', 'parent_footer'))

        # Verify unpriced_cache_read_tokens in sessions.csv for Claude and Codex too.
        from reporting import aggregate, save_report
        for svc, key in (('claude', 'cache_read_input_tokens'), ('codex', 'cached_input_tokens')):
            with tempfile.TemporaryDirectory() as tmp:
                rep = aggregate(
                    svc,
                    [{'response_id': 'x', 'session_id': ROOT, 'model': 'unknown-model',
                      'usage': {'input_tokens': 10, key: 500, 'output_tokens': 5},
                      'footer': '🧱', 'subagent': False}],
                    {ROOT: ('Test', 'original_assigned_title')},
                    {'start': 1, 'end': 2},
                    RATES,
                    {},
                )
                out_dir = save_report(Path(tmp), rep, [], ZoneInfo('UTC'))
                with (out_dir / 'sessions.csv').open() as fp:
                    row = next(csv.DictReader(fp))
                self.assertEqual(int(row['unpriced_cache_read_tokens']), 500)

    def test_service_all_runs_all_three_services(self):
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            obs_start = stamp('2026-12-01T10:00:00Z')
            self._setup_antigravity(base, [
                planner('2026-12-14T10:03:00Z', model='gemini-4-neon', inp=1_000_000, cache=0, out=0, content='Done\n🧱 0x0115'),
            ])
            with patch('session_cost_reports.claude_logs', return_value=(
                     [{'service': 'claude', 'observed': obs_start,
                       'reset': obs_start + WEEK, 'duration': WEEK,
                       'kind': 'weekly limit deadline'}],
                     [], [])), \
                 patch('session_cost_reports.claude_reader.read', return_value=([], {ROOT: ('Claude', 'first_gear')}, {})), \
                 patch('session_cost_reports.claude_context.attribute', return_value={}), \
                 patch('session_cost_reports.scan_codex', return_value=(
                     {'metadata': [], 'files': []},
                     [{'service': 'codex', 'observed': obs_start,
                       'reset': obs_start + WEEK, 'duration': WEEK,
                       'kind': 'codex secondary'}],
                     {}, {})), \
                 patch('session_cost_reports.codex_reader.read', return_value=([], {ROOT: ('Codex', 'first_gear')}, {})), \
                 patch('builtins.print'):
                status = session_cost_reports.main([
                    '--service', 'all',
                    '--home', str(base),
                    '--antigravity-window', '2026-12-14T10:00:00Z', '2026-12-14T11:00:00Z',
                    '--output', str(base / 'reports'),
                    '--as-of', '2026-12-14T12:00:00Z',
                    '--timezone', 'UTC',
                ])
            manifest = json.loads((base / 'reports/latest.json').read_text())
        self.assertEqual(status, 0)
        self.assertEqual(manifest['errors'], [])
        self.assertEqual({r['service'] for r in manifest['reports']}, {'claude', 'codex', 'antigravity'})

    def test_corrupt_database_replaces_stale_manifest(self):
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            ag = self._setup_antigravity(base, [planner('2026-12-14T10:03:00Z')])
            (ag / 'conversation_summaries.db').write_text('not sqlite\n')
            output = base / 'reports'
            output.mkdir()
            (output / 'latest.json').write_text('{"reports":["old"]}')
            with patch('builtins.print'), patch('sys.stderr'):
                status = session_cost_reports.main([
                    '--service', 'antigravity', '--antigravity-home', str(ag),
                    '--antigravity-window', '2026-12-14T10:00:00Z', '2026-12-14T11:00:00Z',
                    '--output', str(output), '--as-of', '2026-12-14T12:00:00Z', '--timezone', 'UTC',
                ])
            manifest = json.loads((output / 'latest.json').read_text())
        self.assertEqual(status, 1)
        self.assertEqual(manifest['reports'], [])
        self.assertIn('not a database', manifest['errors'][0])


if __name__ == '__main__':
    unittest.main()
