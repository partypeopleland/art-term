#!/usr/bin/env python3
"""Run a selected platform's existing regression suite and replace the local HTML report.

Run `python scripts/test-report.py --help` from any directory. The generated report
is deliberately ignored by Git; it describes this invocation only.
"""
from __future__ import annotations

import argparse
from datetime import datetime, timezone
import html
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[1]
REPORT = ROOT / 'docs/test-reports/latest/index.html'
PLATFORMS = ('win', 'apk', 'host')
TITLES = {'win': 'Windows', 'apk': 'Android APK', 'host': 'Linux Host'}
SCENARIOS = {
    'win': [
        ('連線與憑證', '新增、編輯、刪除與重開後保存；原生 DPAPI。'),
        ('終端與分頁', 'Unicode 輸入、resize、分頁隔離與斷線恢復。'),
        ('Screens 與預覽', '原生 MCP 截圖、切換、取消與過期結果。'),
        ('布局與捲動', '分割窗格、原視窗歷史閱讀、追尾與主題。'),
        ('加密搬移', '原生選檔器、錯密碼與匯入後重開。'),
    ],
    'apk': [
        ('連線與 Keystore', '連線 CRUD、重開保存及 Android 金鑰保護。'),
        ('手機終端', 'Unicode、觸控按鍵、分頁、背景與恢復。'),
        ('Screens 與預覽', '原生 MCP 圖片、來源切換與晚到回覆。'),
        ('系統選檔與搬移', 'SAF、加密匯入匯出及錯密碼。'),
        ('更新保留', '同簽章 debug APK 重裝後資料仍可用。'),
    ],
    'host': [
        ('官方 Runtime', '真 PTY、Unicode、resize、session 恢復與清理。'),
        ('預覽與工具', '真 helper、MCP fixture 與圖片傳輸。'),
        ('Host 交易', '安裝、升級、桌面交易與失敗復原 fixture。'),
    ],
}


def h(value: object) -> str:
    return html.escape(str(value), quote=True)


def row(module: str, name: str, status: str, error: str = '') -> dict[str, str]:
    return {'module': module, 'name': name, 'status': status, 'error': error}


def tail_error(output: str, limit: int = 14) -> str:
    lines = [line for line in output.splitlines() if line.strip()]
    return '\n'.join(lines[-limit:])[:4000]


def vitest_rows(log: str) -> list[dict[str, str]]:
    """Read verbose Vitest test lines; never infer a pass from a file summary."""
    tests = []
    for line in log.splitlines():
        plain = re.sub(r'\x1b\[[0-9;]*m', '', line).strip()
        match = re.match(r'^[✓✔×✕] (.+?)(?: \d+ms)?$', plain)
        if not match:
            continue
        label = match.group(1)
        # Vitest verbose prints nested suites with ` > ` and a final test name.
        if ' > ' not in label:
            continue
        module, name = label.rsplit(' > ', 1)
        tests.append(row(module, name, 'FAIL' if plain.startswith(('×', '✕')) else 'PASS'))
    return tests


def run_command(command: list[str], scratch: Path) -> tuple[int, str]:
    try:
        result = subprocess.run(command, cwd=ROOT, text=True, stdout=subprocess.PIPE,
                                stderr=subprocess.STDOUT, errors='replace',
                                env={**os.environ, 'TMPDIR': str(scratch)}, check=False)
        return result.returncode, result.stdout
    except OSError as exc:
        return 127, f'{type(exc).__name__}: {exc}'


def read_step_log(path: Path) -> str:
    """PowerShell 5.1 redirection writes UTF-16 logs; newer runners use UTF-8."""
    content = path.read_bytes()
    encoding = 'utf-16' if content.startswith((b'\xff\xfe', b'\xfe\xff')) else 'utf-8-sig'
    return content.decode(encoding, errors='replace')


VALID_STATUSES = {'PASS', 'FAIL', 'NOT_RUN'}


def normalize_status(value, fallback: str = 'FAIL') -> tuple[str, str]:
    """Normalize a runner status to PASS/FAIL/NOT_RUN; unknown values fail closed."""
    if value is None:
        return fallback, ''
    raw = str(value).strip()
    upper = raw.upper()
    if upper in VALID_STATUSES:
        return upper, ''
    lower = raw.lower()
    if 'not run' in lower or 'not_run' in lower or lower == 'skipped':
        return 'NOT_RUN', ''
    return 'FAIL', f'未知狀態：{raw}'


def read_native_result(platform: str, output: str) -> tuple[list[dict[str, str]], str]:
    """Use only the result path printed by this invocation, never a stale run."""
    result_path = None
    if platform == 'host':
        for line in reversed(output.splitlines()):
            try:
                candidate = json.loads(line)
            except json.JSONDecodeError:
                continue
            if isinstance(candidate, dict) and candidate.get('result'):
                result_path = candidate['result']
                break
    else:
        match = re.search(r'^Result:\s*(.+result\.json)\s*$', output, re.MULTILINE)
        if match:
            result_path = match.group(1)
    if not result_path:
        return [], '測試入口沒有回傳本次 result.json。'
    path = Path(result_path)
    if not path.is_absolute():
        path = ROOT / path
    try:
        # Existing native runners write their result files under ignored target/.
        if not path.resolve().is_relative_to((ROOT / 'target').resolve()):
            raise ValueError('result path is outside target')
        data = json.loads(path.read_text(encoding='utf-8-sig'))
    except (OSError, ValueError, json.JSONDecodeError) as exc:
        return [], f'無法讀取本次結果：{type(exc).__name__}'
    rows = []
    if platform == 'host':
        if not data.get('passed'):
            rows.append(row('Linux Host', '整體結果', 'FAIL', str(data.get('failure') or 'Host 回歸未通過')))
        for name, item in data.get('cases', {}).items():
            passed = bool(item.get('passed')) if isinstance(item, dict) else bool(item)
            rows.append(row('Linux Host', name, 'PASS' if passed else 'FAIL',
                            '' if passed else str(item.get('failure', '案例未通過')) if isinstance(item, dict) else '案例未通過'))
            if isinstance(item, dict):
                for check in item.get('checks', []):
                    ok = bool(check.get('passed'))
                    rows.append(row(name, check.get('script', 'check'), 'PASS' if ok else 'FAIL',
                                    '' if ok else str(check.get('error') or f"exit {check.get('exitCode', '?')}")))
                    for case in check.get('tests', []):
                        st, note = normalize_status(case.get('status', 'FAIL'))
                        rows.append(row(case.get('module', name), case.get('name', 'test'), st, note))
        if not data.get('cleanup'):
            rows.append(row('Linux Host', '測試資源清理', 'FAIL', str(data.get('cleanupFailure', '清理未完成'))))
    else:
        for step in data.get('steps', []):
            name = str(step.get('name', 'step'))
            code = step.get('exitCode', -1)
            recovered = step.get('recoveredBy')
            log_path = Path(step.get('log', ''))
            log = read_step_log(log_path) if log_path.is_file() else ''
            detail = ''
            if code != 0 and not recovered and log:
                detail = tail_error(log)
            if recovered:
                detail = f'初始步驟 exit {code}；由 {recovered} 成功接續。'
            rows.append(row('回歸步驟', name, 'PASS' if code == 0 or recovered else 'FAIL',
                            detail or (f'exit {code}' if code != 0 else '')))
            if name == 'frontend-tests' and log:
                rows.extend(vitest_rows(log))
            if name in ('native-e2e', 'android-native-e2e') and log:
                rows.extend(nested_native_rows(log))
        if not data.get('passed'):
            rows.append(row('回歸步驟', '整體結果', 'FAIL', str(data.get('failure', '原生回歸未通過'))))
    return rows, ''


def nested_native_rows(output: str) -> list[dict[str, str]]:
    """Read the E2E result named in its own log, including per-scenario checks."""
    path = None
    for line in reversed(output.splitlines()):
        try:
            value = json.loads(line)
        except json.JSONDecodeError:
            continue
        if isinstance(value, dict) and value.get('result'):
            path = Path(value['result'])
            break
    if path is None:
        return [row('原生 E2E', '案例結果', 'FAIL', '沒有找到本次 E2E result.json。')]
    if not path.is_absolute():
        path = ROOT / path
    try:
        if not path.resolve().is_relative_to((ROOT / 'target').resolve()):
            raise ValueError('outside target')
        data = json.loads(path.read_text(encoding='utf-8-sig'))
    except (OSError, ValueError, json.JSONDecodeError) as exc:
        return [row('原生 E2E', '案例結果', 'FAIL', f'讀取失敗：{type(exc).__name__}')]
    cases = data.get('scenarios', data.get('cases', {}))
    result = []
    for name, case in cases.items():
        passed = bool(case.get('passed')) if isinstance(case, dict) else bool(case)
        raw_status = case.get('status') if isinstance(case, dict) else None
        if raw_status is not None and str(raw_status).strip():
            status, status_note = normalize_status(raw_status)
            if status == 'PASS' and not passed:
                status = 'FAIL'
        else:
            status = 'PASS' if passed else 'FAIL'
            status_note = ''
        not_run = status == 'NOT_RUN'
        failure = str(case.get('failure', data.get('failure', '案例未通過'))) if isinstance(case, dict) else '案例未通過'
        detail = '' if status in ('PASS', 'NOT_RUN') else (status_note or failure)
        result.append(row('原生 E2E', name, status, detail))
        if isinstance(case, dict):
            checks = case.get('checks', [])
            if isinstance(checks, dict):
                for check_name, value in checks.items():
                    if value is True:
                        check_status, check_detail = ('PASS' if passed else 'FAIL'), ''
                    elif value is False:
                        check_status, check_detail = 'FAIL', '觀測值：False'
                    elif isinstance(value, str) and ('not run' in value.lower() or 'not_run' in value.lower()):
                        check_status, check_detail = 'NOT_RUN', value
                    elif value is None:
                        check_status, check_detail = ('NOT_RUN' if not_run else 'FAIL'), '觀測值：None'
                    else:
                        check_status = 'NOT_RUN' if not_run else ('PASS' if passed else 'FAIL')
                        check_detail = f'觀測值：{value}'
                    result.append(row(name, check_name, check_status, check_detail))
                continue
            for check in checks:
                if isinstance(check, dict):
                    check_name = str(check.get('name', check.get('check', 'check')))
                    ok = bool(check.get('passed', True))
                    result.append(row(name, check_name, 'PASS' if ok else 'FAIL',
                                      '' if ok else str(check.get('error', '檢查未通過'))))
                elif isinstance(check, str):
                    result.append(row(name, check, 'PASS' if passed else 'NOT_RUN'))
    return result


def run_platform(platform: str, scratch: Path) -> list[dict[str, str]]:
    if platform in ('win', 'apk') and os.name != 'nt':
        return [row('執行環境', '需要 Windows 測試主機', 'NOT_RUN', '請在有對應測試工具的 Windows 主機執行。')]
    if platform == 'host' and not sys.platform.startswith('linux'):
        return [row('執行環境', '需要 Linux 測試主機', 'NOT_RUN', '請在 Linux 主機執行。')]
    if platform == 'win':
        command = ['powershell.exe', '-NoProfile', '-File', str(ROOT / 'scripts/test-windows-regression.ps1')]
    elif platform == 'apk':
        command = ['powershell.exe', '-NoProfile', '-File', str(ROOT / 'scripts/test-android-regression.ps1')]
    else:
        command = [sys.executable, str(ROOT / 'scripts/linux-regression/run.py'), '--host-fixtures']
    code, output = run_command(command, scratch)
    rows, error = read_native_result(platform, output)
    if error:
        rows.append(row('測試入口', '結果檔', 'FAIL', error + '\n' + tail_error(output)))
    if code != 0 and not any(item['status'] == 'FAIL' for item in rows):
        rows.append(row('測試入口', '執行失敗', 'FAIL', tail_error(output) or f'exit {code}'))
    if not rows:
        rows.append(row('測試入口', '未取得案例結果', 'FAIL', tail_error(output)))
    return rows


def badge(status: str) -> str:
    return f'<span class="badge {h(status.lower())}">{h(status)}</span>'


def render(results: dict[str, list[dict[str, str]]], selected: list[str], source: str, when: str) -> str:
    counts = {p: {s: sum(r['status'] == s for r in results[p]) for s in ('PASS', 'FAIL', 'NOT_RUN')} for p in PLATFORMS}
    panels = []
    for platform in PLATFORMS:
        scenarios = ''.join(f'<li><strong>{h(name)}</strong><p>{h(description)}</p></li>'
                            for name, description in SCENARIOS[platform])
        records = []
        for item in results[platform]:
            error = f'<pre>{h(item["error"])}</pre>' if item['error'] else ''
            records.append(f'<article class="record" data-status="{h(item["status"])}">'
                           f'<div class="record-head">{badge(item["status"])}<span>{h(item["module"])}</span>'
                           f'<strong>{h(item["name"])}</strong></div>{error}</article>')
        stats = counts[platform]
        panels.append(f'<section class="panel" id="tab-{platform}" role="tabpanel" hidden>'
                      f'<div class="panel-title"><h2>{h(TITLES[platform])}</h2>'
                      f'<p>{stats["PASS"]} 通過 · {stats["FAIL"]} 失敗 · {stats["NOT_RUN"]} 未執行</p></div>'
                      f'<div class="columns"><aside><h3>測試情境清單</h3><p class="hint">情境是保護目標；右側才是本次實際執行結果。</p>'
                      f'<ul class="scenarios">{scenarios}</ul></aside><div class="results">'
                      f'<div class="results-head"><h3>本次測試報告</h3><label><input type="checkbox" class="failed-only"> 只看失敗</label></div>'
                      f'{"".join(records)}</div></div></section>')
    overall = ''.join(f'<div class="card"><strong>{h(TITLES[p])}</strong><span>{badge("FAIL" if counts[p]["FAIL"] else "NOT_RUN" if counts[p]["NOT_RUN"] else "PASS")}</span>'
                      f'<small>{counts[p]["PASS"]} 通過 · {counts[p]["FAIL"]} 失敗 · {counts[p]["NOT_RUN"]} 未執行</small></div>' for p in PLATFORMS)
    commands = '<code>python scripts/test-report.py win</code><code>python scripts/test-report.py apk</code><code>python3 scripts/test-report.py host</code><code>python scripts/test-report.py all</code>'
    return f'''<!doctype html><html lang="zh-Hant"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><title>art-term 測試報告</title>
<style>:root{{font-family:system-ui,sans-serif;color-scheme:light dark;--bg:#f5f6f8;--paper:#fff;--ink:#182235;--muted:#607087;--line:#d8dee8}}@media(prefers-color-scheme:dark){{:root{{--bg:#111923;--paper:#1b2633;--ink:#edf3fa;--muted:#acbacc;--line:#3b4b5d}}}}*{{box-sizing:border-box}}body{{margin:0;background:var(--bg);color:var(--ink)}}main{{max-width:1280px;margin:auto;padding:28px}}h1{{margin:0 0 8px}}h2,h3{{margin:0}}p{{line-height:1.5}}.hint,.meta{{color:var(--muted)}}.tabs{{display:flex;gap:6px;overflow:auto;border-bottom:1px solid var(--line);margin:24px 0}}.tabs button{{border:0;border-bottom:3px solid transparent;background:none;color:var(--ink);padding:12px 16px;cursor:pointer;white-space:nowrap;font:inherit}}.tabs button[aria-selected=true]{{border-color:#3383e3;font-weight:700}}.panel-title,.results-head,.record-head{{display:flex;align-items:center;gap:10px;flex-wrap:wrap}}.panel-title{{justify-content:space-between}}.columns{{display:grid;grid-template-columns:minmax(230px,1fr) minmax(0,2fr);gap:20px}}aside,.results,.card,.intro{{background:var(--paper);border:1px solid var(--line);border-radius:10px;padding:18px}}.results{{min-width:0}}.results-head{{justify-content:space-between;margin-bottom:14px}}.scenarios{{padding-left:20px}}.scenarios li{{margin:16px 0}}.scenarios p{{margin:4px 0;color:var(--muted)}}.record{{border-top:1px solid var(--line);padding:12px 0}}.record-head strong{{flex-basis:100%}}.record-head span:not(.badge){{color:var(--muted);font-size:.9rem}}.badge{{border-radius:20px;padding:3px 9px;font-size:.78rem;font-weight:700;background:#d6eadb;color:#155c30}}.badge.fail{{background:#f8d5d4;color:#8c2222}}.badge.not_run{{background:#ece6d6;color:#68541b}}pre{{white-space:pre-wrap;overflow-wrap:anywhere;background:var(--bg);padding:12px;border-radius:6px}}.cards{{display:grid;grid-template-columns:repeat(3,1fr);gap:12px;margin:18px 0}}.card{{display:grid;gap:8px}}.card small{{color:var(--muted)}}code{{display:block;background:var(--paper);border:1px solid var(--line);padding:12px;margin:8px 0;overflow:auto}}@media(max-width:760px){{main{{padding:16px}}.columns,.cards{{grid-template-columns:1fr}}}}</style></head><body><main><h1>art-term 測試報告</h1><p class="meta">產生時間：{h(when)} · 來源：{h(source)} · 本次選擇：{h(', '.join(selected))}</p><nav class="tabs" role="tablist" aria-label="報告分頁"><button role="tab" aria-selected="true" aria-controls="tab-overview">總覽</button><button role="tab" aria-selected="false" aria-controls="tab-win">Windows</button><button role="tab" aria-selected="false" aria-controls="tab-apk">Android APK</button><button role="tab" aria-selected="false" aria-controls="tab-host">Linux Host</button><button role="tab" aria-selected="false" aria-controls="tab-commands">指令與落地</button></nav><section class="panel" id="tab-overview" role="tabpanel"><div class="intro"><h2>本次執行摘要</h2><p>只有這次選定的平台有執行結果；其他平台標示未執行。PASS 僅表示對應入口當次通過，不代表真機或未列出的測試已驗證。</p></div><div class="cards">{overall}</div></section>{''.join(panels)}<section class="panel" id="tab-commands" role="tabpanel" hidden><div class="intro"><h2>指令與落地</h2><p>從專案根目錄選擇改動的平台執行；<code>all</code> 必須明確指定，且需要各平台對應主機。未具備環境的平台會標成 NOT_RUN，整體回傳非零。</p>{commands}<p>最新報告：<code>docs/test-reports/latest/index.html</code>。每次執行覆寫；報告是本機產物，不自動提交或傳送。</p><p>Windows 原生／WebView2、Android 模擬器與實機、Linux 官方 Runtime 各有不同環境門檻。請參照 docs/platforms/ 下的回歸測試說明。</p></div></section></main><script>const tabs=[...document.querySelectorAll('[role=tab]')];function show(button){{for(const tab of tabs){{const selected=tab===button;tab.setAttribute('aria-selected',selected);document.getElementById(tab.getAttribute('aria-controls')).hidden=!selected}}}}for(const tab of tabs)tab.addEventListener('click',()=>show(tab));for(const box of document.querySelectorAll('.failed-only'))box.addEventListener('change',()=>{{for(const item of box.closest('.results').querySelectorAll('.record'))item.hidden=box.checked&&item.dataset.status!=='FAIL'}})</script></body></html>'''


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('platform', choices=(*PLATFORMS, 'all'), help='Run only this platform, or explicitly request all')
    args = parser.parse_args()
    selected = list(PLATFORMS) if args.platform == 'all' else [args.platform]
    scratch_root = Path.home() / 'tmp'
    scratch_root.mkdir(exist_ok=True)
    with tempfile.TemporaryDirectory(prefix='art-term-report-', dir=scratch_root) as scratch_name:
        scratch = Path(scratch_name)
        results = {platform: [row('執行範圍', '本次未選擇', 'NOT_RUN')] for platform in PLATFORMS}
        for platform in selected:
            print(f'[{platform}] running', flush=True)
            results[platform] = run_platform(platform, scratch)
        source_result = subprocess.run(['git', 'rev-parse', '--short=12', 'HEAD'], cwd=ROOT,
                                       text=True, capture_output=True, check=False)
        source = source_result.stdout.strip() if source_result.returncode == 0 else 'unknown'
        dirty_result = subprocess.run(['git', 'status', '--porcelain'], cwd=ROOT,
                                      text=True, capture_output=True, check=False)
        if dirty_result.returncode == 0 and dirty_result.stdout.strip():
            source += ' (uncommitted changes)'
        when = datetime.now(timezone.utc).strftime('%Y-%m-%d %H:%M UTC')
        REPORT.parent.mkdir(parents=True, exist_ok=True)
        temporary = REPORT.with_suffix('.tmp')
        temporary.write_text(render(results, selected, source, when), encoding='utf-8')
        temporary.replace(REPORT)
    failed = any(item['status'] == 'FAIL' for platform in selected for item in results[platform])
    incomplete = any(item['status'] == 'NOT_RUN' for platform in selected for item in results[platform])
    print(f'Report: {REPORT}')
    print('Result: ' + ('FAIL' if failed else 'NOT_RUN' if incomplete else 'PASS'))
    return 1 if failed or incomplete else 0


if __name__ == '__main__':
    raise SystemExit(main())
