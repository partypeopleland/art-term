#!/usr/bin/env python3
"""Unit tests for .github/scripts/check_pr_body.py."""

import importlib.util
from pathlib import Path
import unittest

SCRIPT = Path(__file__).resolve().parent / 'check_pr_body.py'
spec = importlib.util.spec_from_file_location('check_pr_body', SCRIPT)
MOD = importlib.util.module_from_spec(spec)
spec.loader.exec_module(MOD)

VALID_BODY = """## 1. 關聯 Issue
Closes #66

## 2. 變更摘要
- 新增 PR 格式檢查

## 3. 測試與 CI 覆蓋
| 項目 | 狀態 |
|---|---|
| unittest | PASS |
| windows | NOT_RUN |

## 4. 風險與回滾
- 低風險，revert 本 PR 即可回滾

## 5. Review 與狀態交接
- 待審查
"""


class CheckPrBodyTests(unittest.TestCase):
    def test_valid_body_and_subheadings_and_hash_issue(self):
        self.assertEqual(MOD.validate_pr_body(VALID_BODY), [])
        with_sub = VALID_BODY.replace('| 項目 | 狀態 |\n|---|---|\n| unittest | PASS |\n| windows | NOT_RUN |', '### Testing on Linux\n- PASS')
        self.assertEqual(MOD.validate_pr_body(with_sub), [])
        with_hash = VALID_BODY.replace('Closes #66', '#66\nCloses #66')
        self.assertEqual(MOD.validate_pr_body(with_hash), [])

    def test_html_comments_do_not_satisfy_requirements(self):
        template_unfilled = """## 1. 關聯 Issue
<!-- Refs #66 -->
Refs #

## 2. 變更摘要
- test

## 3. 測試與 CI 覆蓋
<!-- PASS / FAIL / NOT_RUN -->

## 4. 風險與回滾
- low

## 5. Review 與狀態交接
- next
"""
        errs = MOD.validate_pr_body(template_unfilled)
        self.assertTrue(any('關聯 Issue' in e for e in errs))
        self.assertTrue(any('測試與 CI 覆蓋' in e for e in errs))

    def test_fenced_template_and_wrong_section_fail(self):
        fenced = f'````markdown\n```\ninner\n```\n{VALID_BODY}\n````\n'
        self.assertNotEqual(MOD.validate_pr_body(fenced), [])
        wrong_section = """## 1. 關聯 Issue

## 2. 變更摘要
Closes #66 PASS

## 3. 測試與 CI 覆蓋

## 4. 風險與回滾
low

## 5. Review 與狀態交接
next
"""
        errs = MOD.validate_pr_body(wrong_section)
        self.assertTrue(any('關聯 Issue' in e for e in errs))
        self.assertTrue(any('測試與 CI 覆蓋' in e for e in errs))


if __name__ == '__main__':
    unittest.main()
