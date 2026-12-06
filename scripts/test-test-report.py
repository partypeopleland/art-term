#!/usr/bin/env python3
"""Focused checks for the report adapter's parsing and honest run status."""
import importlib.util
import json
from pathlib import Path
import tempfile
import unittest

HERE = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location('test_report', HERE / 'test-report.py')
report = importlib.util.module_from_spec(spec)
spec.loader.exec_module(report)


class ReportTests(unittest.TestCase):
    def test_vitest_rows_only_actual_cases(self):
        output = ' ✓ tests/terminal.test.ts > terminal > accepts Unicode 7ms\n'
        output += ' × tests/terminal.test.ts > terminal > rejects stale 3ms\n'
        output += ' Test Files  1 failed (1)\n'
        rows = report.vitest_rows(output)
        self.assertEqual([(r['name'], r['status']) for r in rows],
                         [('accepts Unicode', 'PASS'), ('rejects stale', 'FAIL')])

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


if __name__ == '__main__':
    unittest.main()
