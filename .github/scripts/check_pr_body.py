#!/usr/bin/env python3
"""Validate that a PR body follows the required 5-section format."""

import os
import re
import sys

SECTION_SPECS = (
    ('issue', '關聯 Issue', re.compile(r'^(?:1\.\s*)?(?:關聯\s*Issue|Linked\s*Issue|Issue)\b', re.IGNORECASE)),
    ('summary', '變更摘要', re.compile(r'^(?:2\.\s*)?(?:變更摘要|Summary|Changes)\b', re.IGNORECASE)),
    ('testing', '測試與 CI 覆蓋', re.compile(r'^(?:3\.\s*)?(?:測試與\s*CI|測試與驗證|Testing|Verification|CI\s*覆蓋)', re.IGNORECASE)),
    ('risk', '風險與回滾', re.compile(r'^(?:4\.\s*)?(?:風險與回滾|風險|Risk|Rollback)', re.IGNORECASE)),
    ('review', 'Review 與狀態交接', re.compile(r'^(?:5\.\s*)?(?:Review|審查|交接|Handoff)', re.IGNORECASE)),
)

ISSUE_LINK_RE = re.compile(
    r'\b(?:Closes|Fixes|Refs|Resolves)\s*:?\s*(?:[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+)?#(\d+)\b',
    re.IGNORECASE,
)
TEST_STATUS_RE = re.compile(r'\b(?:PASS|FAIL|NOT_RUN)\b')
HTML_COMMENT_RE = re.compile(r'<!--.*?-->', re.DOTALL)


def extract_sections(text):
    """Split markdown into {section_key: section_body}, ignoring fenced code blocks and keeping sub-headings."""
    lines = (text or '').splitlines()
    sections = {}
    fence_char = ''
    fence_len = 0
    cur_key = None
    cur_level = 0
    cur_buf = []

    def _flush():
        if cur_key is not None and cur_key not in sections:
            sections[cur_key] = '\n'.join(cur_buf).strip()

    for line in lines:
        stripped = line.lstrip()
        if fence_char:
            if re.match(rf'^{re.escape(fence_char)}{{{fence_len},}}\s*$', stripped):
                fence_char = ''
                fence_len = 0
            if cur_key is not None:
                cur_buf.append(line)
            continue
        fm = re.match(r'^(`{3,}|~{3,})', stripped)
        if fm:
            fence_char = fm.group(1)[0]
            fence_len = len(fm.group(1))
            if cur_key is not None:
                cur_buf.append(line)
            continue
        # Require whitespace after # so `#66` is never mistaken for an H1 heading.
        m = re.match(r'^(#{1,6})\s+(.+?)\s*$', line)
        if m:
            level = len(m.group(1))
            title = m.group(2).strip()
            if cur_key is not None and level > cur_level:
                cur_buf.append(line)
                continue
            matched_key = None
            if level <= 3:
                for key, _, pat in SECTION_SPECS:
                    if pat.search(title):
                        matched_key = key
                        break
            if matched_key is not None or (cur_key is not None and level <= cur_level):
                _flush()
                cur_key = matched_key
                cur_level = level if matched_key is not None else 0
                cur_buf = []
                continue
        if cur_key is not None:
            cur_buf.append(line)
    _flush()
    return sections


def validate_pr_body(body):
    """Return list of validation errors (empty list means valid)."""
    cleaned = HTML_COMMENT_RE.sub('', body or '')
    if not cleaned.strip():
        return ['PR 內文不可為空；請填寫 5 段固定格式。']

    errors = []
    sections = extract_sections(cleaned)
    for key, label, _ in SECTION_SPECS:
        if key not in sections:
            errors.append(f'缺少必要段落標題：{label}')

    if 'issue' in sections and not ISSUE_LINK_RE.search(sections['issue']):
        errors.append('「關聯 Issue」段落缺少結構化 Issue 關聯（例如 `Closes #66` 或 `Refs #66`）。')

    if 'testing' in sections and not TEST_STATUS_RE.search(sections['testing']):
        errors.append('「測試與 CI 覆蓋」段落缺少明確狀態標記（至少需標示 `PASS`、`FAIL` 或 `NOT_RUN`）。')

    return errors


def main():
    body = os.environ.get('PR_BODY', '')
    errors = validate_pr_body(body)
    if errors:
        print('PR 格式檢查未通過：', file=sys.stderr)
        for err in errors:
            print(f'  - {err}', file=sys.stderr)
        return 1
    print('OK: PR 5 段固定格式檢查通過。')
    return 0


if __name__ == '__main__':
    raise SystemExit(main())
