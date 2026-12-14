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
import time

ROOT = Path(__file__).resolve().parents[1]
REPORT = ROOT / 'docs/test-reports/latest/index.html'
PLATFORMS = ('win', 'apk', 'host')
TITLES = {'win': 'Windows', 'apk': 'Android APK', 'host': 'Linux Host'}
SCENARIOS = {'win': [('connection', 'W-01', '用存好的 Host 清單連上 Linux Host', '日常連線不用重打位址'), ('connection', 'W-02', 'Host 位址打錯時，顯示連不上而不是當掉', '錯誤有提示、程式不崩潰'), ('connection', 'W-03', '網路瞬斷後，畫面顯示已斷線', '你不會對著死掉的連線打字'), ('sessions', 'W-04', '新建 session 後，出現在清單裡', '開新工作區找得到'), ('sessions', 'W-05', '在多個 session 之間切換，畫面跟著換', '切換不會看到別人的畫面'), ('sessions', 'W-06', '斷線重連後，接回原本那個 session', '工作到一半斷線不歸零'), ('sessions', 'W-07', '關閉 session 後，清單與 Host 端同步移除', '不會留殭屍 session'), ('terminal', 'W-08', '大量輸出捲動時，畫面不閃爍、不漏字', '跑 log 時看得清楚'), ('terminal', 'W-09', '視窗縮放後，文字自動 reflow 且 Host 端尺寸同步', '拉視窗不會把版面拉爛'), ('terminal', 'W-10', '中文寬字元對齊，不會疊字或錯位', '中文輸出可讀'), ('terminal', 'W-11', '往上捲可以看回 scrollback 歷史', '錯過的輸出找得回來'), ('input', 'W-12', '一般按鍵原樣送到 Host', '打什麼就是什麼'), ('input', 'W-13', 'Ctrl+C／方向鍵等特殊鍵正確傳送', '中斷與編輯操作可用'), ('input', 'W-14', '貼上多行文字時一次送完，不逐字卡住', '貼指令不痛苦')], 'apk': [('connection', 'A-01', '連上存好的 Host 並進入 Shell', '打開 App 就能開始工作'), ('connection', 'A-02', 'Wi-Fi 切到行動網路後，自動重連', '出門移動中不斷線'), ('connection', 'A-03', 'Host 沒開時，顯示連不上並可重試', '不會卡在轉圈圈'), ('sessions', 'A-04', '新建／切換／關閉 session', '手機上也能管理多個工作區'), ('sessions', 'A-05', 'App 切到背景再回來，接回原 session 且畫面是最新的', '回個訊息回來，工作還在'), ('sessions', 'A-06', '鎖屏解鎖後連線狀態正確恢復', '放下手機一下不用重連半天'), ('terminal', 'A-07', '手指觸控捲動可看 scrollback', '手機上找歷史輸出'), ('terminal', 'A-08', '字體縮放後版面不跑掉', '字調大也讀得下去'), ('terminal', 'A-09', '直向／橫向切換後尺寸同步到 Host', '轉個方向不會版面錯亂'), ('input', 'A-10', '軟鍵盤彈出時，輸入行不被遮住', '看得到自己在打什麼'), ('input', 'A-11', '特殊鍵工具列：Esc／Ctrl／方向鍵／Tab 可用', '手機鍵盤沒有的鍵補得回來'), ('input', 'A-12', 'Ctrl 組合鍵（如 Ctrl+C）正確送出', '中斷指令做得到'), ('input', 'A-13', '輸入法預測字不會被誤送到 Host', '注音打一半不會先送出半成品')], 'host': [('shell', 'H-01', '客戶端連入後可執行指令並拿到輸出', '最基本的路是通的'), ('shell', 'H-02', '指令的結束碼正確回傳', '客戶端分得出成功失敗'), ('shell', 'H-03', '長時間指令執行中，連線保持不中斷', '跑大指令不會被切掉'), ('screen', 'H-04', '建立 Screen 會話後可 attach／detach', '會話進出正常'), ('screen', 'H-05', '客戶端斷線，會話留在 Host 上不消失', '這是 art-term 的核心價值——人走，會話在'), ('screen', 'H-06', '同一個會話先後被 win 與 apk 接回，畫面一致', '換裝置接著做，看到同一個進度'), ('protocol', 'H-07', '客戶端版本太舊時，給出明確的不相容提示', '版本問題一眼看出，不用猜'), ('protocol', 'H-08', '格式錯誤的訊息被拒絕，服務不崩潰', '壞輸入打不死服務'), ('stability', 'H-09', '多個客戶端同時連線互不干擾', 'PC 與手機同時連沒問題'), ('stability', 'H-10', 'Host 服務重啟後，會話的存續行為符合預期', '重啟會發生什麼，先講清楚')]}

# Native runner case names are the source of truth for scenario grouping.
CASE_SCENARIOS = {
    'win': {'inline-scroll': 'W-11'},
    'apk': {'A-LIFECYCLE': 'A-05'},
    'host': {'L-RUNTIME': 'H-01'},
}


def h(value: object) -> str:
    return html.escape(str(value), quote=True)


def row(module: str, name: str, status: str, error: str = '',
        scenario: str = '', duration: str = '', source: str = '') -> dict[str, str]:
    return {'module': module, 'name': name, 'status': status, 'error': error,
            'scenario': scenario, 'duration': duration, 'source': source}


def tail_error(output: str, limit: int = 14) -> str:
    lines = [line for line in output.splitlines() if line.strip()]
    return '\n'.join(lines[-limit:])[:4000]


def vitest_rows(log: str) -> list[dict[str, str]]:
    """Read verbose Vitest test lines; never infer a pass from a file summary."""
    tests = []
    for line in log.splitlines():
        plain = re.sub(r'\x1b\[[0-9;]*m', '', line).strip()
        match = re.match(r'^[✓✔×✕] (.+?)(?: (\d+)ms)?$', plain)
        if not match:
            continue
        label = match.group(1)
        # Vitest verbose prints nested suites with ` > ` and a final test name.
        if ' > ' not in label:
            continue
        module, name = label.rsplit(' > ', 1)
        tests.append(row(module, name, 'FAIL' if plain.startswith(('×', '✕')) else 'PASS',
                         duration=f'{match.group(2)} ms' if match.group(2) else ''))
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


def record_status(record) -> tuple[str, str]:
    if not isinstance(record, dict):
        return ('PASS' if record is True else 'FAIL'), ''
    values = [normalize_status(record[key]) for key in ('status', 'result') if key in record]
    for status in ('FAIL', 'NOT_RUN'):
        for value in values:
            if value[0] == status:
                return value
    if 'passed' in record:
        return ('PASS' if record['passed'] is True else 'FAIL'), ''
    return ('PASS' if values and all(value[0] == 'PASS' for value in values) else 'FAIL'), ''


def pending_reason(record) -> str:
    if isinstance(record, dict):
        return str(record.get('reason') or record.get('failure') or record.get('error') or record.get('status') or '測試入口未提供未執行原因')
    return '測試入口未提供未執行原因'


def read_native_result(platform: str, output: str) -> tuple[list[dict[str, str]], str]:
    """Use only the result path printed by this invocation, never a stale run."""
    result_path = None
    if platform == 'host':
        for line in reversed(output.splitlines()):
            try:
                candidate = json.loads(line)
            except json.JSONDecodeError:
                continue
            if isinstance(candidate, dict) and isinstance(candidate.get('result'), str) and candidate['result']:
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
        if not isinstance(data, dict):
            raise ValueError('expected a result object')
    except (OSError, ValueError, json.JSONDecodeError) as exc:
        return [], f'無法讀取本次結果：{type(exc).__name__}'
    rows = []
    result_source = str(path)
    if platform == 'host':
        cases = data.get('cases')
        if data.get('passed') is not True:
            rows.append(row('Linux Host', '整體結果', 'FAIL', str(data.get('failure') or 'Host 回歸未通過')))
        if not isinstance(cases, dict) or (not cases and data.get('passed') is True):
            return rows, 'Host 結果缺少案例。'
        for name, item in cases.items():
            status, note = record_status(item)
            failure = item.get('failure', '案例未通過') if isinstance(item, dict) else '案例未通過'
            rows.append(row('Linux Host', name, status, (note or str(failure)) if status == 'FAIL' else pending_reason(item) if status == 'NOT_RUN' else '', scenario=CASE_SCENARIOS['host'].get(name, ''), source=result_source))
            if isinstance(item, dict):
                checks = item.get('checks', [])
                if not isinstance(checks, list) or any(not isinstance(check, dict) for check in checks):
                    return rows, f'{name} 的檢查格式錯誤。'
                for check in checks:
                    status, note = record_status(check)
                    rows.append(row(name, check.get('script', 'check'), status,
                                    (note or str(check.get('error') or f"exit {check.get('exitCode', '?')}"))
                                    if status == 'FAIL' else pending_reason(check) if status == 'NOT_RUN' else '', scenario=CASE_SCENARIOS['host'].get(name, ''), source=result_source))
                    tests = check.get('tests', [])
                    if not isinstance(tests, list) or any(not isinstance(case, dict) for case in tests):
                        return rows, f'{name} 的子案例格式錯誤。'
                    for case in tests:
                        st, note = record_status(case)
                        rows.append(row(case.get('module', name), case.get('name', 'test'), st, note or pending_reason(case) if st == 'NOT_RUN' else note, scenario=CASE_SCENARIOS['host'].get(name, ''), source=result_source))
        if data.get('cleanup') is not True:
            rows.append(row('Linux Host', '測試資源清理', 'FAIL', str(data.get('cleanupFailure', '清理未完成'))))
    else:
        steps = data.get('steps')
        if not isinstance(steps, list) or (not steps and data.get('passed') is True):
            return rows, '原生結果缺少執行步驟。'
        successful_steps = {
            step.get('name') for step in steps
            if isinstance(step, dict) and isinstance(step.get('name'), str)
            and type(step.get('exitCode')) is int and step['exitCode'] == 0
        }
        for step in steps:
            if not isinstance(step, dict):
                rows.append(row('回歸步驟', '結果格式', 'FAIL', '步驟必須是物件。'))
                continue
            name = str(step.get('name', 'step'))
            code = step.get('exitCode', -1)
            if type(code) is not int:
                rows.append(row('回歸步驟', name, 'FAIL', '退出碼必須是整數。'))
                continue
            recovery = step.get('recoveredBy')
            recovered = isinstance(recovery, str) and recovery != name and recovery in successful_steps
            log_path = Path(step['log']) if isinstance(step.get('log'), str) else Path()
            log = read_step_log(log_path) if log_path.is_file() else ''
            detail = ''
            if code != 0 and not recovered and log:
                detail = tail_error(log)
            if recovered:
                detail = f'初始步驟 exit {code}；由 {recovery} 成功接續。'
            duration = f'{step["durationSeconds"]} s' if step.get('durationSeconds') is not None else ''
            rows.append(row('回歸步驟', name, 'PASS' if code == 0 or recovered else 'FAIL',
                            detail or (f'exit {code}' if code != 0 else ''), duration=duration, source=str(log_path) if log_path.is_file() else result_source))
            if name == 'frontend-tests' and log:
                rows.extend(vitest_rows(log))
            if name in ('native-e2e', 'android-native-e2e') and log:
                rows.extend(nested_native_rows(log, platform))
        if data.get('passed') is not True:
            rows.append(row('回歸步驟', '整體結果', 'FAIL', str(data.get('failure', '原生回歸未通過'))))
    return rows, ''


def nested_native_rows(output: str, platform: str = 'apk') -> list[dict[str, str]]:
    """Read the E2E result named in its own log, including per-scenario checks."""
    path = None
    for line in reversed(output.splitlines()):
        try:
            value = json.loads(line)
        except json.JSONDecodeError:
            continue
        if isinstance(value, dict) and isinstance(value.get('result'), str) and value['result']:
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
        if not isinstance(data, dict):
            raise ValueError('expected a result object')
    except (OSError, ValueError, json.JSONDecodeError) as exc:
        return [row('原生 E2E', '案例結果', 'FAIL', f'讀取失敗：{type(exc).__name__}')]
    cases = data.get('scenarios', data.get('cases', {}))
    if not isinstance(cases, dict) or not cases:
        return [row('原生 E2E', '案例結果', 'FAIL', str(data.get('failure') or '本次 E2E 結果缺少案例。'))]
    result = []
    result_source = str(path)
    for name, case in cases.items():
        scenario = CASE_SCENARIOS[platform].get(name, '')
        status, status_note = record_status(case)
        failure = str(case.get('failure', data.get('failure', '案例未通過'))) if isinstance(case, dict) else '案例未通過'
        detail = pending_reason(case) if status == 'NOT_RUN' else '' if status == 'PASS' else (status_note or failure)
        result.append(row('原生 E2E', name, status, detail, scenario=scenario, source=result_source))
        if isinstance(case, dict):
            checks = case.get('checks', [])
            if isinstance(checks, dict):
                for check_name, value in checks.items():
                    check_status = status
                    check_detail = ''
                    if value is False:
                        check_status, check_detail = 'FAIL', '觀測值：False'
                    elif value is None:
                        check_status, check_detail = ('NOT_RUN' if status == 'NOT_RUN' else 'FAIL'), '觀測值：None'
                    elif isinstance(value, str):
                        label = value.partition(':')[0].strip().upper()
                        if label in {'NOT RUN', 'NOT_RUN', 'SKIPPED'} or value.lower().startswith('not run '):
                            check_status, check_detail = 'NOT_RUN', value
                        elif label in {'FAIL', 'FAILED', 'ERROR', 'BLOCKED', 'TIMEOUT', 'UNKNOWN'}:
                            check_status, check_detail = 'FAIL', value
                        else:
                            check_detail = f'觀測值：{value}'
                    elif value is not True:
                        check_detail = f'觀測值：{value}'
                    result.append(row(name, check_name, check_status, check_detail, scenario=scenario, source=result_source))
                continue
            if not isinstance(checks, list):
                result.append(row(name, '檢查格式', 'FAIL', '檢查必須是陣列或物件。', scenario=scenario, source=result_source))
                continue
            for check in checks:
                if isinstance(check, dict):
                    check_name = str(check.get('name', check.get('check', 'check')))
                    check_status, note = record_status(check)
                    if check_status == 'PASS':
                        check_status = status
                    result.append(row(name, check_name, check_status,
                                      (note or str(check.get('error', '檢查未通過'))) if check_status == 'FAIL' else pending_reason(check) if check_status == 'NOT_RUN' else '', scenario=scenario, source=result_source))
                elif isinstance(check, str):
                    result.append(row(name, check, status, pending_reason(case) if status == 'NOT_RUN' else '', scenario=scenario, source=result_source))
                else:
                    result.append(row(name, '檢查格式', 'FAIL', '檢查項目必須是字串或物件。', scenario=scenario, source=result_source))
    if 'passed' in data and data['passed'] is not True and not any(item['status'] == 'FAIL' for item in result):
        result.append(row('原生 E2E', '整體結果', 'FAIL', str(data.get('failure') or '原生 E2E 未通過。')))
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


def render(results: dict[str, list[dict[str, str]]], selected: list[str], source: str, when: str, elapsed: dict[str, float] | None = None) -> str:
    elapsed = elapsed or {}
    results = {p: list(results[p]) for p in PLATFORMS}
    counts = {p: {s: sum(r['status'] == s for r in results[p])
                  for s in ('PASS', 'FAIL', 'NOT_RUN')} for p in PLATFORMS}
    symbols = {'PASS': '✓', 'FAIL': '✗', 'NOT_RUN': '–'}
    panels = []
    for platform in PLATFORMS:
        scenario_list = SCENARIOS[platform]
        left = ''
        for module in dict.fromkeys(item[0] for item in scenario_list):
            left += f'<div class="scenario-module"><h4>{h(module)}</h4><ul class="scenarios">'
            left += ''.join(f'<li><strong>{h(code)} · {h(behavior)}</strong><p>保護：{h(protection)}</p></li>'
                            for group, code, behavior, protection in scenario_list if group == module)
            left += '</ul></div>'
        groups = []
        for _, code, behavior, _ in [*scenario_list, ('', '', '其他測試與執行步驟', '')]:
            items = [item for item in results[platform] if item.get('scenario', '') == code]
            if not items:
                continue
            modules = []
            for module in dict.fromkeys(item['module'] for item in items):
                lines = []
                for item in items:
                    if item['module'] != module:
                        continue
                    status = item['status']
                    duration = item.get('duration') or ('pending' if status == 'NOT_RUN' else '耗時未記錄')
                    reason = f'<pre class="pending-reason">原因：{h(item.get("error") or "測試入口未提供未執行原因")}</pre>' if status == 'NOT_RUN' else ''
                    source_name = item.get('source') or '測試入口未提供檔案出處'
                    passed_note = f'<pre class="pass-note">{h(item["error"])}</pre>' if status == 'PASS' and item.get('error') else ''
                    error = (f'<pre class="error">ERROR · 來源：{h(source_name)}\n'
                             f'{h(item["error"] or "測試入口未提供錯誤原文")}</pre>') if status == 'FAIL' else reason
                    lines.append(f'<article class="test-line" data-status="{h(status)}">'
                                 f'<span class="mark {h(status.lower())}" aria-label="{h(status)}">{symbols[status]}</span>'
                                 f'<span class="test-name">{h(item["name"])}</span>'
                                 f'<span class="duration">{h(duration)}</span>{error}{passed_note}</article>')
                modules.append(f'<div class="module"><h5>{h(module)}</h5>{"".join(lines)}</div>')
            groups.append(f'<section class="scenario-group"><h4>{h(code + " · " if code else "")}'
                          f'{h(behavior)}</h4>{"".join(modules)}</section>')
        stats = counts[platform]
        total = f'{elapsed[platform]:.1f}s' if platform in elapsed else '總耗時未記錄'
        summary = (f'{stats["PASS"]} passing · {stats["FAIL"]} failing · '
                   f'{stats["NOT_RUN"]} pending · {total}')
        covered = {item.get('scenario') for item in results[platform] if item.get('scenario') and item['status'] != 'NOT_RUN'}
        gaps = [(code, behavior) for _, code, behavior, _ in scenario_list if code not in covered]
        gap_html = ''.join(f'<li>{h(code)} · {h(behavior)}</li>' for code, behavior in gaps)
        panels.append(f'<section class="panel" id="tab-{platform}" role="tabpanel" hidden>'
                      f'<div class="panel-title"><h2>{h(TITLES[platform])}</h2><p>{h(summary)}</p></div>'
                      f'<div class="columns"><aside><h3>測試情境清單</h3>'
                      f'<p class="hint">每條情境說明正在保護的行為。</p>'
                      f'{left}<h3>設計情境覆蓋缺口（非本次測試列）</h3><p class="hint">{len(gaps)} 項尚無可對應的 runner 證據；不計入本次退出碼。</p><ul class="scenarios">{gap_html}</ul></aside>'
                      f'<div class="terminal"><div class="terminal-bar"><span class="dots">● ● ●</span>'
                      f'<span>{h(TITLES[platform])} / test report</span></div>'
                      f'<div class="terminal-body"><div class="results-head"><h3>本次測試報告</h3>'
                      f'<label><input type="checkbox" class="failed-only"> 只看失敗</label></div>'
                      f'{"".join(groups)}<div class="terminal-summary">Results: {h(summary)}</div>'
                      f'</div></div></div></section>')
    overall = ''.join(f'<div class="card"><strong>{h(TITLES[p])}</strong>'
                      f'<span>{badge("FAIL" if counts[p]["FAIL"] else "NOT_RUN" if counts[p]["NOT_RUN"] else "PASS")}</span>'
                      f'<small>{counts[p]["PASS"]} 通過 · {counts[p]["FAIL"]} 失敗 · '
                      f'{counts[p]["NOT_RUN"]} 未執行</small></div>' for p in PLATFORMS)
    commands = ''.join(f'<code>{command}</code>' for command in
                       ('python scripts/test-report.py win', 'python scripts/test-report.py apk',
                        'python3 scripts/test-report.py host', 'python scripts/test-report.py all'))
    style = '''
:root{font-family:system-ui,sans-serif;color-scheme:light;--bg:#f4f1ea;--paper:#fffdf8;--ink:#1c1a15;--muted:#55503f;--line:#d8d2c0}
*{box-sizing:border-box}body{margin:0;background:var(--bg);color:var(--ink)}main{max-width:1280px;margin:auto;padding:28px}h1{margin:0 0 8px}h2,h3,h4,h5{margin:0}p{line-height:1.5}.hint,.meta{color:var(--muted)}
.tabs{display:flex;gap:6px;overflow:auto;border-bottom:1px solid var(--line);margin:24px 0}.tabs button{border:0;border-bottom:3px solid transparent;background:none;color:var(--ink);padding:12px 16px;cursor:pointer;white-space:nowrap;font:inherit}.tabs button[aria-selected=true]{border-color:#3784df;font-weight:700}.panel-title{display:flex;align-items:center;justify-content:space-between;gap:12px;flex-wrap:wrap}.columns{display:grid;grid-template-columns:minmax(0,1fr) minmax(0,1fr);gap:20px}
aside,.card,.intro{background:var(--paper);border:1px solid var(--line);border-radius:10px;padding:18px}aside{align-self:start}.scenarios{list-style:none;padding:0;margin:10px 0 0}.scenarios li{padding:13px 0;border-top:1px solid var(--line)}.scenarios p{margin:5px 0 0;color:var(--muted)}
.terminal{min-width:0;overflow:hidden;border-radius:10px;border:1px solid #33362c;background:#171a17;color:#d7e0d2;font:14px/1.5 ui-monospace,SFMono-Regular,Consolas,monospace}.terminal-bar{display:flex;align-items:center;gap:20px;padding:10px 16px;background:#20251e;color:#b3ae9c;border-bottom:1px solid #33362c}.dots{color:#ef7272;letter-spacing:3px}.terminal-body{padding:20px}.results-head{display:flex;justify-content:space-between;align-items:center;gap:10px;flex-wrap:wrap;margin-bottom:20px}.results-head label{font-size:13px;cursor:pointer}.scenario-group{margin:0 0 24px}.scenario-group h4{color:#a8e063;margin-bottom:9px}.module{margin:0 0 12px 14px}.module h5{color:#a8e063;font-weight:600;margin-bottom:4px}.test-line{display:grid;grid-template-columns:18px minmax(0,1fr) auto;gap:8px;padding:3px 0 3px 14px;align-items:start}.mark.pass{color:#6fce8f}.mark.fail{color:#ff7a72}.mark.not_run{color:#d0a34b}.test-name{overflow-wrap:anywhere}.duration{color:#91a2b7;white-space:nowrap}.pass-note{grid-column:2/4;margin:4px 0 8px;color:#8fe0a8;white-space:pre-wrap}.pending-reason{grid-column:2/4;margin:4px 0 8px;color:#d0a34b;white-space:pre-wrap}.error{grid-column:2/4;margin:4px 0 10px;padding:10px 12px;white-space:pre-wrap;overflow-wrap:anywhere;background:#302027;color:#ffc0bd;border-left:3px solid #ff7777}.terminal-summary{border-top:1px solid #405067;padding-top:13px;color:#dce9f8;font-weight:700}
.scenario-module{margin-top:18px}.scenario-module h4{color:#0e6b4f;border-bottom:1px solid var(--line);padding-bottom:6px}.test-line[hidden],.module[hidden],.scenario-group[hidden]{display:none!important}@media(prefers-color-scheme:dark){:root{--bg:#131511;--paper:#1c1f1a;--ink:#eceade;--muted:#b3ae9c;--line:#33362c}.terminal{background:#0b0d0b}.scenario-module h4{color:#4cc79b}}.badge{border-radius:20px;padding:3px 9px;font-size:.78rem;font-weight:700;background:#d6eadb;color:#155c30}.badge.fail{background:#f8d5d4;color:#8c2222}.badge.not_run{background:#ece6d6;color:#68541b}.cards{display:grid;grid-template-columns:repeat(3,1fr);gap:12px;margin:18px 0}.card{display:grid;gap:8px}.card small{color:var(--muted)}code{display:block;background:var(--paper);border:1px solid var(--line);padding:12px;margin:8px 0;overflow:auto}
@media(max-width:760px){main{padding:16px}.columns,.cards{grid-template-columns:1fr}.terminal-body{padding:14px}.test-line{grid-template-columns:18px minmax(0,1fr)}.duration{grid-column:2}.error{grid-column:2}}
'''
    return f'''<!doctype html><html lang="zh-Hant"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><title>art-term 測試報告</title><style>{style}</style></head><body><main><h1>art-term 測試報告</h1><p class="meta">產生時間：{h(when)} · 來源：{h(source)} · 本次選擇：{h(', '.join(selected))}</p><nav class="tabs" role="tablist" aria-label="報告分頁"><button role="tab" aria-selected="true" aria-controls="tab-overview">總覽</button><button role="tab" aria-selected="false" aria-controls="tab-win">Windows</button><button role="tab" aria-selected="false" aria-controls="tab-apk">Android APK</button><button role="tab" aria-selected="false" aria-controls="tab-host">Linux Host</button><button role="tab" aria-selected="false" aria-controls="tab-commands">指令與落地</button></nav><section class="panel" id="tab-overview" role="tabpanel"><div class="intro"><h2>本次執行摘要</h2><p>只有這次選定的平台有執行結果；其他平台標示未執行。PASS 僅表示對應入口當次通過，不代表真機或未列出的測試已驗證。設計情境覆蓋缺口另列於各平台左欄，不計入執行統計。</p></div><div class="cards">{overall}</div></section>{''.join(panels)}<section class="panel" id="tab-commands" role="tabpanel" hidden><div class="intro"><h2>指令與落地</h2><p>從專案根目錄選擇改動的平台執行；<code>all</code> 必須明確指定，且需要各平台對應主機。未具備環境的平台會標成 NOT_RUN，整體回傳非零。</p>{commands}<p>最新報告：<code>docs/test-reports/latest/index.html</code>。每次執行覆寫；報告是本機產物，不自動提交或傳送。</p><p>Windows 原生／WebView2、Android 模擬器與實機、Linux 官方 Runtime 各有不同環境門檻。請參照 docs/platforms/ 下的回歸測試說明。</p></div></section></main><script>const tabs=[...document.querySelectorAll('[role=tab]')];function show(button){{for(const tab of tabs){{const selected=tab===button;tab.setAttribute('aria-selected',selected);tab.tabIndex=selected?0:-1;document.getElementById(tab.getAttribute('aria-controls')).hidden=!selected}}}}show(tabs[0]);for(const tab of tabs){{tab.addEventListener('click',()=>show(tab));tab.addEventListener('keydown',event=>{{let index=tabs.indexOf(tab);if(event.key==='ArrowRight')index=(index+1)%tabs.length;else if(event.key==='ArrowLeft')index=(index-1+tabs.length)%tabs.length;else if(event.key==='Home')index=0;else if(event.key==='End')index=tabs.length-1;else return;event.preventDefault();show(tabs[index]);tabs[index].focus()}})}}for(const box of document.querySelectorAll('.failed-only'))box.addEventListener('change',()=>{{const terminal=box.closest('.terminal');for(const item of terminal.querySelectorAll('.test-line'))item.hidden=box.checked&&item.dataset.status!=='FAIL';for(const module of terminal.querySelectorAll('.module'))module.hidden=box.checked&&!module.querySelector('.test-line[data-status="FAIL"]');for(const group of terminal.querySelectorAll('.scenario-group'))group.hidden=box.checked&&!group.querySelector('.test-line[data-status="FAIL"]')}})</script></body></html>'''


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
        elapsed = {}
        for platform in selected:
            print(f'[{platform}] running', flush=True)
            started = time.perf_counter()
            results[platform] = run_platform(platform, scratch)
            elapsed[platform] = time.perf_counter() - started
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
        temporary.write_text(render(results, selected, source, when, elapsed), encoding='utf-8')
        temporary.replace(REPORT)
    failed = any(not results[platform] or any(item['status'] == 'FAIL' for item in results[platform])
                 for platform in selected)
    incomplete = any(item['status'] == 'NOT_RUN' for platform in selected for item in results[platform])
    print(f'Report: {REPORT}')
    print('Result: ' + ('FAIL' if failed else 'NOT_RUN' if incomplete else 'PASS'))
    return 1 if failed or incomplete else 0


if __name__ == '__main__':
    raise SystemExit(main())
