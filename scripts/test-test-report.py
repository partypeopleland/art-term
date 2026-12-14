#!/usr/bin/env python3
"""Focused checks for the report adapter's parsing and honest run status."""
import importlib.util
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch
from html.parser import HTMLParser

HERE = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location('test_report', HERE / 'test-report.py')
report = importlib.util.module_from_spec(spec)
spec.loader.exec_module(report)


class ReportTests(unittest.TestCase):
    def test_design_gaps_are_separate_from_runner_exit_status(self):
        class Structure(HTMLParser):
            def __init__(self):
                super().__init__()
                self.stack = []
            def handle_starttag(self, tag, attrs):
                if tag == 'div' and self.stack and self.stack[-1] == 'ul':
                    raise AssertionError('div nested directly in ul')
                if tag not in ('input', 'meta'):
                    self.stack.append(tag)
            def handle_endtag(self, tag):
                self.assert_close(tag)
            def assert_close(self, tag):
                if not self.stack or self.stack.pop() != tag:
                    raise AssertionError(f'invalid close: {tag}')
        results = {p: [report.row('scope', 'not selected', 'NOT_RUN')] for p in report.PLATFORMS}
        results['host'] = [report.row('runtime', 'real case', 'PASS', scenario='H-01')]
        page = report.render(results, ['host'], 'head', 'now')
        parser = Structure()
        parser.feed(page)
        self.assertEqual(parser.stack, [])
        self.assertIn('1 passing · 0 failing · 0 pending', page)
        self.assertIn('9 項尚無可對應', page)
        self.assertIn('ArrowRight', page)
        with tempfile.TemporaryDirectory() as directory:
            with patch.object(report, 'REPORT', Path(directory) / 'index.html'), \
                 patch.object(report, 'run_platform', return_value=results['host']), \
                 patch.object(report.sys, 'argv', ['test-report.py', 'host']):
                self.assertEqual(report.main(), 0)
            with patch.object(report, 'REPORT', Path(directory) / 'index.html'), \
                 patch.object(report, 'run_platform', return_value=[report.row('runner', 'not run', 'NOT_RUN')]), \
                 patch.object(report.sys, 'argv', ['test-report.py', 'host']):
                self.assertNotEqual(report.main(), 0)
            with patch.object(report, 'REPORT', Path(directory) / 'index.html'), \
                 patch.object(report, 'run_platform', return_value=[report.row('runner', 'failed', 'FAIL')]), \
                 patch.object(report.sys, 'argv', ['test-report.py', 'host']):
                self.assertNotEqual(report.main(), 0)
            with patch.object(report, 'REPORT', Path(directory) / 'index.html'), \
                 patch.object(report, 'run_platform', return_value=[]), \
                 patch.object(report.sys, 'argv', ['test-report.py', 'host']):
                self.assertNotEqual(report.main(), 0)

    def test_pass_notes_and_unknown_status(self):
        self.assertEqual(report.record_status({'status': 'BLOCKED', 'passed': True})[0], 'FAIL')
        results = {p: [] for p in report.PLATFORMS}
        results['apk'] = [report.row('step', 'recovered', 'PASS', 'initial exit 1; resumed'),
                          report.row('native', 'observation', 'PASS', '觀測值：1.2.3')]
        page = report.render(results, ['apk'], 'head', 'now')
        self.assertIn('initial exit 1; resumed', page)
        self.assertIn('觀測值：1.2.3', page)
        self.assertEqual(page.count('pass-note'), 3)

    def test_report_requires_a_successful_recovery_step(self):
        original = report.ROOT
        with tempfile.TemporaryDirectory() as directory:
            try:
                report.ROOT = Path(directory)
                target = report.ROOT / 'target'
                target.mkdir()
                path = target / 'result.json'
                steps = [{'name': 'build', 'exitCode': 1, 'recoveredBy': 'assemble'}]
                path.write_text(json.dumps({'passed': True, 'steps': steps}))
                result = f'Result: {path}'
                rows, error = report.read_native_result('apk', result)
                self.assertEqual(error, '')
                self.assertEqual([item['status'] for item in rows], ['FAIL'])
                steps.append({'name': 'assemble', 'exitCode': 0})
                path.write_text(json.dumps({'passed': True, 'steps': steps}))
                rows, error = report.read_native_result('apk', result)
                self.assertEqual(error, '')
                self.assertEqual([item['status'] for item in rows], ['PASS', 'PASS'])
            finally:
                report.ROOT = original

    def test_native_cases_cannot_pass_on_missing_or_invalid_evidence(self):
        original = report.ROOT
        with tempfile.TemporaryDirectory() as directory:
            try:
                report.ROOT = Path(directory)
                target = report.ROOT / 'target'
                target.mkdir()
                path = target / 'result.json'
                log = json.dumps({'result': str(path)})
                examples = (
                    {'passed': True},
                    {'scenarios': []},
                    {'scenarios': {'case': {'passed': 'false'}}},
                    {'scenarios': {'case': {'passed': True, 'checks': [{'name': 'missing flag'}]}}},
                    {'scenarios': {'case': {'passed': True, 'checks': 1}}},
                )
                for data in examples:
                    with self.subTest(data=data):
                        path.write_text(json.dumps(data))
                        self.assertIn('FAIL', [item['status'] for item in report.nested_native_rows(log)])
            finally:
                report.ROOT = original

    def test_conflicting_status_and_observations_keep_native_report_incomplete(self):
        original = report.ROOT
        with tempfile.TemporaryDirectory() as directory:
            try:
                report.ROOT = Path(directory)
                target = report.ROOT / 'target'
                target.mkdir()
                path = target / 'result.json'
                path.write_text(json.dumps({'passed': False, 'scenarios': {
                    'blocked': {'passed': True, 'status': 'BLOCKED', 'checks': ['child']},
                    'unrun': {'passed': True, 'status': 'NOT_RUN', 'checks': {'flag': True}},
                    'observed': {'passed': True, 'checks': {
                        'failure text': 'ERROR: timeout', 'explicit fail': 'FAIL',
                        'skipped check': 'skipped', 'version': '1.2.3',
                    }},
                    'structured': {'passed': True, 'checks': [
                        {'name': 'skipped record', 'status': 'NOT_RUN'},
                        {'name': 'failed record', 'passed': True, 'result': 'FAIL'},
                    ]},
                }}))
                rows = report.nested_native_rows(json.dumps({'result': str(path)}))
                self.assertEqual({r['name']: r['status'] for r in rows}, {
                    'blocked': 'FAIL', 'child': 'FAIL', 'unrun': 'NOT_RUN', 'flag': 'NOT_RUN',
                    'observed': 'PASS', 'failure text': 'FAIL', 'explicit fail': 'FAIL',
                    'skipped check': 'NOT_RUN', 'version': 'PASS', 'structured': 'PASS',
                    'skipped record': 'NOT_RUN', 'failed record': 'FAIL',
                })
                path.write_text(json.dumps({'passed': False, 'scenarios': {'verified': {'passed': True}}}))
                rows = report.nested_native_rows(json.dumps({'result': str(path)}))
                self.assertEqual([r['status'] for r in rows], ['PASS', 'FAIL'])
                path.write_text(json.dumps({'passed': True, 'cleanup': True, 'cases': {
                    'L-01': {'passed': True, 'status': 'BLOCKED'},
                }}))
                rows, error = report.read_native_result('host', json.dumps({'result': str(path)}))
                self.assertEqual(error, '')
                self.assertEqual([r['status'] for r in rows], ['FAIL'])
            finally:
                report.ROOT = original

    def test_vitest_rows_only_actual_cases(self):
        output = ' ✓ tests/terminal.test.ts > terminal > accepts Unicode 7ms\n'
        output += ' × tests/terminal.test.ts > terminal > rejects stale 3ms\n'
        output += ' Test Files  1 failed (1)\n'
        output += ' ✓ tests/terminal.test.ts > terminal > handles tests in name 2ms\n'
        rows = report.vitest_rows(output)
        self.assertEqual([(r['name'], r['status']) for r in rows],
                         [('accepts Unicode', 'PASS'), ('rejects stale', 'FAIL'),
                          ('handles tests in name', 'PASS')])

    def test_render_escapes_failure_and_marks_other_platforms_unrun(self):
        results = {p: [report.row('scope', 'not selected', 'NOT_RUN')] for p in report.PLATFORMS}
        results['host'] = [report.row('Runtime', 'test <input>', 'FAIL', 'ERROR: <script>')]
        page = report.render(results, ['host'], 'abc123', '2026-12-06 18:00 UTC')
        self.assertIn('ERROR: &lt;script&gt;', page)
        self.assertNotIn('ERROR: <script>', page)
        self.assertIn('test &lt;input&gt;', page)
        self.assertIn('NOT_RUN', page)
        self.assertIn('id="tab-host"', page)

    def test_native_result_never_reuses_earlier_run(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / 'result.json'
            path.write_text('{"passed": true, "cases": {"L-RUNTIME": {"passed": true}}}')
            rows, error = report.read_native_result('host', '')
            self.assertEqual(rows, [])
            self.assertIn('沒有回傳', error)

    def test_nested_android_cases_from_current_result(self):
        original = report.ROOT
        with tempfile.TemporaryDirectory() as directory:
            try:
                report.ROOT = Path(directory)
                target = report.ROOT / 'target'
                target.mkdir()
                result_path = target / 'result.json'
                result_path.write_text(json.dumps({'cases': {
                    'A-CRUD': {'passed': True, 'checks': ['create', 'reload']},
                    'A-TERM': {'passed': False, 'failure': 'ERROR: disconnected'},
                    'A-SAF': {'passed': False, 'status': 'not run after prior failure'},
                }}))
                rows = report.nested_native_rows(json.dumps({'result': str(result_path)}))
                self.assertIn(('A-CRUD', 'PASS'), [(r['name'], r['status']) for r in rows])
                self.assertIn(('A-TERM', 'FAIL'), [(r['name'], r['status']) for r in rows])
                self.assertIn(('A-SAF', 'NOT_RUN'), [(r['name'], r['status']) for r in rows])
            finally:
                report.ROOT = original

    def test_utf16_powershell_logs_keep_cases_and_errors(self):
        original = report.ROOT
        with tempfile.TemporaryDirectory() as directory:
            try:
                report.ROOT = Path(directory)
                target = report.ROOT / 'target'
                target.mkdir()
                nested_path = target / 'native-result.json'
                nested_path.write_text(json.dumps({'cases': {
                    'W-TERM': {'passed': False, 'failure': 'ERROR: 連線中斷'},
                }}), encoding='utf-8')
                native_log = target / 'native.log'
                native_log.write_text(json.dumps({'result': str(nested_path)}) + '\nERROR: 連線中斷',
                                      encoding='utf-16')
                frontend_log = target / 'frontend.log'
                frontend_log.write_text(' ✓ tests/terminal.test.ts > terminal > 中文測試 3ms\n',
                                        encoding='utf-16')
                result_path = target / 'result.json'
                result_path.write_text(json.dumps({'passed': False, 'failure': 'native failed',
                    'steps': [
                        {'name': 'frontend-tests', 'exitCode': 0, 'log': str(frontend_log)},
                        {'name': 'native-e2e', 'exitCode': 1, 'log': str(native_log)},
                    ]}), encoding='utf-8')
                rows, error = report.read_native_result('win', f'Result: {result_path}')
                self.assertEqual(error, '')
                self.assertIn(('中文測試', 'PASS'), [(r['name'], r['status']) for r in rows])
                self.assertIn(('W-TERM', 'FAIL'), [(r['name'], r['status']) for r in rows])
                self.assertTrue(any('ERROR: 連線中斷' in r['error'] for r in rows))
            finally:
                report.ROOT = original

    def test_host_failure_before_cases_shows_reason(self):
        original = report.ROOT
        with tempfile.TemporaryDirectory() as directory:
            try:
                report.ROOT = Path(directory)
                target = report.ROOT / 'target'
                target.mkdir()
                result_path = target / 'result.json'
                result_path.write_text(json.dumps({'passed': False, 'failure': 'ERROR: PTY unavailable',
                                                   'cases': {}, 'cleanup': True}), encoding='utf-8')
                rows, error = report.read_native_result('host', json.dumps({'result': str(result_path)}))
                self.assertEqual(error, '')
                self.assertEqual(len(rows), 1)
                self.assertEqual(rows[0]['status'], 'FAIL')
                self.assertEqual(rows[0]['error'], 'ERROR: PTY unavailable')
            finally:
                report.ROOT = original

    def test_dict_checks_mark_false_as_fail_and_not_run_as_not_run(self):
        original = report.ROOT
        with tempfile.TemporaryDirectory() as directory:
            try:
                report.ROOT = Path(directory)
                target = report.ROOT / 'target'
                target.mkdir()
                result_path = target / 'result.json'
                result_path.write_text(json.dumps({'scenarios': {
                    'screens': {
                        'passed': True,
                        'checks': {
                            'directMcp': True,
                            'unexpectedFalse': False,
                            'historyPanel': 'NOT_RUN: manual handoff',
                            'latencyMs': 42.5,
                        },
                    },
                }}), encoding='utf-8')
                rows = report.nested_native_rows(json.dumps({'result': str(result_path)}))
                by_name = {r['name']: r for r in rows}
                self.assertEqual(by_name['directMcp']['status'], 'PASS')
                self.assertEqual(by_name['unexpectedFalse']['status'], 'FAIL')
                self.assertEqual(by_name['historyPanel']['status'], 'NOT_RUN')
                self.assertEqual(by_name['latencyMs']['status'], 'PASS')
            finally:
                report.ROOT = original

    def test_unknown_status_fails_closed_into_fail_count(self):
        original = report.ROOT
        with tempfile.TemporaryDirectory() as directory:
            try:
                report.ROOT = Path(directory)
                target = report.ROOT / 'target'
                target.mkdir()
                result_path = target / 'result.json'
                result_path.write_text(json.dumps({
                    'passed': True,
                    'cleanup': True,
                    'cases': {
                        'L-CUSTOM': {
                            'passed': True,
                            'checks': [{
                                'script': 'custom.py',
                                'passed': True,
                                'tests': [{'module': 'm', 'name': 'blocked-case', 'status': 'BLOCKED'}],
                            }],
                        },
                    },
                }), encoding='utf-8')
                rows, error = report.read_native_result('host', json.dumps({'result': str(result_path)}))
                self.assertEqual(error, '')
                blocked = next(r for r in rows if r['name'] == 'blocked-case')
                self.assertEqual(blocked['status'], 'FAIL')
                self.assertIn('BLOCKED', blocked['error'])
            finally:
                report.ROOT = original


if __name__ == '__main__':
    unittest.main()
