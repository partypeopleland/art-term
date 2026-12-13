"""Bounded local Windows native regression; no private hosts or mocked IPC."""
import argparse
import json
import os
from pathlib import Path
import re
import secrets
import subprocess
import sys
import time
import tomllib
import uuid
from fixture import Fixture
from mcp_fixture import McpFixture
from webview import App, HIDDEN, require, sha
from selenium.webdriver.common.by import By
from selenium.webdriver.common.keys import Keys
from selenium.webdriver.support.ui import Select
from selenium.webdriver.common.action_chains import ActionChains
from selenium.webdriver.common.actions.wheel_input import ScrollOrigin

ROOT = Path(__file__).resolve().parents[2]


def safe_output(value):
    allowed = ROOT / 'target' / 'windows-regression'
    raw = Path(value).absolute()
    require(raw.resolve().is_relative_to(allowed), 'output root outside target/windows-regression')
    for parent in [raw, *raw.parents]:
        require(not parent.is_symlink() and not parent.is_junction(), 'output path contains reparse point')
        if parent == ROOT:
            break
    raw.mkdir(parents=True, exist_ok=True)
    return raw.resolve()


def row_node(app, identity):
    return app.wait(lambda: next((e for e in app.find('[data-connection-id="' + identity + '"]') if e.is_displayed()), None))


def row_action(app, identity, action):
    return row_node(app, identity).find_element(By.CSS_SELECTOR, '[data-action="' + action + '"]')


def wait_toast(app, text):
    app.wait(lambda: text in app.node('connection-toast').text)


def add_connection(app, kind, name, url, token):
    app.manage()
    app.node('runtime-create').click()
    app.node('connection-type-' + kind).click()
    app.fill('name', name)
    app.fill('base-url', url)
    app.fill('credential', token)
    app.click('儲存', '[data-testid=runtime-host-form] button')
    wait_toast(app, '儲存成功')
    app.wait(lambda: not app.find('[data-testid=runtime-host-form]'))
    values = app.screens() if kind == 'screen' else app.profiles()
    return next(v for v in values if v['name'] == name)


def add(app, fixture, name='Regression runtime'):
    return add_connection(app, 'host', name, fixture.origin, fixture.credential)


def test_connection(app, identity):
    row_action(app, identity, 'test').click()
    wait_toast(app, '連線測試成功')


def crud(app, fixture, config):
    app.launch(config)
    require(app.profiles() == [] and not config.exists(), 'missing TOML must remain absent and empty')
    profile = add(app, fixture)
    test_connection(app, profile['id'])
    require(fixture.credential not in config.read_text(), 'credential leaked to TOML')
    row_action(app, profile['id'], 'edit').click()
    app.fill('name', 'Renamed Agent')
    app.node('connection-type-agent').click()
    require(app.node('credential').get_attribute('value') == '', 'edit must not read credential back')
    app.click('儲存', '[data-testid=runtime-host-form] button')
    wait_toast(app, '儲存成功')
    app.wait(lambda: app.profiles()[0]['revision'] == profile['revision'] + 1)
    renamed = app.profiles()[0]
    require(renamed['id'] == profile['id'] and renamed['category'] == 'agent', 'edit identity/category mismatch')
    app.close()
    document = tomllib.loads(config.read_text(encoding='utf-8-sig'))
    require(document['schema_version'] in (5, 6) and bool(document['connections'][0]['credential_ciphertext']), 'DPAPI persistence absent')
    app.launch(config)
    require(app.profiles() == [renamed], 'restart changed saved profile')
    app.manage()
    test_connection(app, renamed['id'])
    row_action(app, renamed['id'], 'delete').click()
    app.node('confirm-delete').click()
    app.wait(lambda: app.profiles() == [])
    app.close()
    app.launch(config)
    require(app.profiles() == [], 'deleted last profile reappeared')
    add(app, fixture)
    app.close()
    # Public capability metadata is an existing supported TOML input, not new UI.
    text = config.read_text(encoding='utf-8-sig')
    text = text.replace('category = "host"', 'category = "host"\ndesktop_transport = "runtime-mcp"\ncoding_cli = { id = "fixture-cli", name = "Fixture CLI", command = "fixture-cli", args = ["--literal", "a b"] }')
    config.write_text(text, encoding='utf-8')
    app.launch(config)
    return {'missingFileUnchanged': True, 'uiAddTestEditDelete': True, 'dpapiRestart': True, 'lastDeleteRestartEmpty': True}


def label(name):
    return 's-' + name[4:12] if name.startswith('th2-') else name


def inline_scroll(app, fixture):
    app.main_page()
    name = create_shell(app, fixture, app.profiles()[0])
    fixture.append_lines(name, 1, 1100)
    css = '.pane:not([style*="display: none"]) .xterm-screen'
    def text():
        return app.driver.execute_script('const h=document.querySelector(arguments[0]),b=h?.getBoundingClientRect();return h?[...h.querySelectorAll(".xterm-rows>div")].filter(e=>{const r=e.getBoundingClientRect();return r.bottom>b.top&&r.top<b.bottom}).map(e=>e.innerText).join("\\n"):"";', css)
    def wait_inline(stage, predicate): return app.wait(predicate)
    wait_inline('initial-live-rows', lambda: 'ROW-1100' in text())
    app.driver.execute_script('window.__inlineOriginal=document.querySelector(arguments[0]).closest(".xterm")', css)
    screen = app.wait(lambda: next((e for e in app.find('.pane .xterm-screen') if e.is_displayed()), None))
    live = text()
    ActionChains(app.driver).scroll_from_origin(ScrollOrigin.from_element(screen), 0, -34).perform()
    wait_inline('same-renderer-first-wheel', lambda: text()!=live)
    require(not app.find('.desktop-history,.history-viewport,[data-testid=history-close]'), 'second renderer remains')
    require(app.driver.execute_script('return window.__inlineOriginal===document.querySelector(arguments[0]).closest(".xterm")',css),'original xterm replaced')
    for _ in range(6): ActionChains(app.driver).scroll_from_origin(ScrollOrigin.from_element(screen),0,-5000).perform()
    wait_inline('thousand-original-rows', lambda:'ROW-0001' in text())
    held=text()
    fixture.append_lines(name,1101,25)
    app.driver.execute_async_script('const done=arguments[0];setTimeout(done,200)')
    require(text()==held,'new output moved held original viewport')
    for _ in range(6): ActionChains(app.driver).scroll_from_origin(ScrollOrigin.from_element(screen),0,5000).perform()
    wait_inline('latest-live-rows',lambda:'ROW-1125' in text())
    def probe(marker, expected, absent='', erase=False):
        app.driver.execute_script(r"""
const p=window.__reg.latency={name:arguments[0],marker:arguments[1],expected:arguments[2],absent:arguments[3],erase:arguments[4]};
const root=[...document.querySelectorAll('.pane')].find(e=>e.getBoundingClientRect().width>0);
const observer=new MutationObserver(()=>{const text=root.querySelector('.xterm-rows')?.textContent||'';
if(p.received && !p.scheduled && text.includes(p.expected) && (!p.absent || !text.includes(p.absent))){p.scheduled=true;requestAnimationFrame(()=>requestAnimationFrame(()=>{p.painted=performance.now();observer.disconnect();}));}});
observer.observe(root,{subtree:true,childList:true,characterData:true});
""", 'openab:' + name, marker, expected, absent, erase)

    marker = '中文測試X'
    probe(marker, marker)
    app.terminal(marker)
    wait_inline('unicode-or-backspace-paint', lambda: app.driver.execute_script('return !!window.__reg.latency.painted;'))
    unicode_ms = app.driver.execute_script('return window.__reg.latency.painted-window.__reg.latency.received;')
    require(unicode_ms < 150, f'Unicode commit adds rendering delay ({unicode_ms:.1f}ms)')
    probe('', '中文測試', marker, True)
    app.terminal(Keys.BACKSPACE)
    wait_inline('unicode-or-backspace-paint', lambda: app.driver.execute_script('return !!window.__reg.latency.painted;'))
    backspace_ms = app.driver.execute_script('return window.__reg.latency.painted-window.__reg.latency.received;')
    require(backspace_ms < 150, f'Backspace adds rendering delay ({backspace_ms:.1f}ms)')
    app.driver.save_screenshot(str(app.run / 'workspace-inline-original-xterm.png'))
    events = [e for e in fixture.snapshot()['events'] if e['method']=='history' and e['name']==name]
    require(any(e['action']=='scroll' and e.get('lines',0)<=-1 for e in events),'first34px earlier-row scroll absent')
    require(not any(e['action'] in ('viewport','older','ack','keep','terminalMouse') for e in events),'snapshot or platform-only request remains')
    require(app.driver.execute_script('return window.__inlineOriginal===document.querySelector(arguments[0]).closest(".xterm")',css),'xterm changed during full loop')
    return {'sameOriginalXterm':True,'thousandRowsVisible':True,'heldContinuousOutput':True,'naturalDownFollow':True,
            'unicodeCommitIpcToPaintMs':unicode_ms,'backspaceIpcToPaintMs':backspace_ms,'noSnapshotPolling':True}


def create_shell(app, fixture, profile):
    app.main_page()
    before = set(fixture.snapshot()['sessions'])
    css = '[data-testid="runtime-' + profile['id'] + '"] .new-connection'
    app.wait(lambda: next((e for e in app.find(css) if e.is_enabled() and e.is_displayed()), None)).click()
    def created():
        return next((name for name in fixture.snapshot()['sessions'] if name not in before and name.startswith('th2-')), None)
    name = app.wait(created)
    app.wait(lambda: any(e.text == label(name) for e in app.find('.tab .name')))
    app.wait(lambda: any(e.is_displayed() for e in app.find('.toolbar .status.live')))
    app.wait(lambda: fixture.snapshot()['sessions'][name]['bootstrap'])
    return name


def active_tab(app, name):
    app.connect_page()
    tab = app.wait(lambda: next((e for e in app.find('.tab') if e.find_element(By.CSS_SELECTOR, '.name').text == label(name)), None))
    tab.click()
    return tab


def terminal(app, fixture):
    # Management is a modal above Settings, close it before Main navigation.
    for element in app.find('.runtime-host-backdrop > .runtime-hosts > header button'):
        if element.is_displayed() and element.text == '關閉': element.click()
    profile = app.profiles()[0]
    work_a = create_shell(app, fixture, profile)
    app.terminal('UNICODE_繁體測試' + Keys.ENTER)
    app.wait(lambda: app.contains(work_a, 'UNICODE_繁體測試'))
    app.wait(lambda: app.driver.execute_script('return window.__reg.acks>0;'))
    require(app.driver.execute_script("return [...document.querySelectorAll('.xterm-rows')].some(e=>e.textContent.includes('UNICODE_繁體測試'))"), 'Unicode not rendered by real xterm')
    require(not app.find('[data-testid=launch-coding-cli]'), 'deprecated launch-coding-cli button remains')
    app.terminal("fixture-cli --literal 'a b'" + Keys.ENTER)
    app.wait(lambda: "fixture-cli --literal 'a b'\r" in fixture.snapshot()['sessions'][work_a]['input'])
    work_b = create_shell(app, fixture, profile)
    app.terminal('SECOND_TAB' + Keys.ENTER)
    app.wait(lambda: app.contains(work_b, 'SECOND_TAB'))
    require(not app.contains(work_a, 'SECOND_TAB') and not app.contains(work_b, 'UNICODE_繁體測試'), 'tab outputs crossed bindings')
    active_tab(app, work_a)
    before_size = fixture.snapshot()['sessions'][work_a]['resizes']
    app.driver.set_window_size(1090, 760)
    app.wait(lambda: fixture.snapshot()['sessions'][work_a]['resizes'] != before_size)
    app.wait(lambda: app.driver.execute_script('return window.__reg.acks>2;'))
    before = fixture.snapshot()
    require(len(before['sessions'][work_a]['attaches']) == 1, 'initial attach count mismatch')
    fixture.disconnect(work_a)
    app.wait(lambda: len(fixture.snapshot()['sessions'][work_a]['attaches']) == 2, 25)
    after = fixture.snapshot()
    first, resumed = after['sessions'][work_a]['attaches']
    require(first['tokenHash'] == resumed['tokenHash'], 'recovery minted another token')
    require(resumed['since'] == before['sessions'][work_a]['historyBytes'] and resumed['since'] > 0, 'recovery did not use rendered cursor')
    require(after['sessions'][work_a]['input'] == before['sessions'][work_a]['input'], 'recovery replayed input')
    # Reader helpers may reopen; the work Shell must keep its original binding.
    mutations = lambda state: [e for e in state['events'] if e['method'] in ('POST', 'DELETE', 'bootstrap') and not (e.get('name') or '').startswith('mcshot-')]
    require(mutations(after) == mutations(before), 'recovery created/renewed/deleted/bootstrap work session')
    app.terminal('AFTER_RECOVERY' + Keys.ENTER)
    app.wait(lambda: app.contains(work_a, 'AFTER_RECOVERY'))
    active_tab(app, work_b).find_element(By.CSS_SELECTOR, 'button.close').click()
    app.wait(lambda: not fixture.snapshot()['sessions'][work_b]['attached'])
    app.main_page()
    root = '[data-testid="runtime-' + profile['id'] + '"]'
    app.wait(lambda: [e for e in app.find(root + ' .host-identity') if e.is_enabled()])[0].click()
    def attach():
        return next((e for e in app.find(root + ' .attach-button') if label(work_b) in e.text and e.is_displayed() and e.is_enabled()), None)
    # Multiple sessions initially use the expandable count button.
    if not attach():
        app.wait(lambda: next((e for e in app.find(root + ' .connection-summary') if e.is_displayed()), None)).click()
    app.wait(attach).click()
    app.wait(lambda: len(fixture.snapshot()['sessions'][work_b]['attaches']) == 2)
    renewed = [e for e in fixture.snapshot()['events'] if e.get('action') == 'renew']
    require(len(renewed) == 1 and renewed[0]['name'] == work_b, 'explicit selection did not renew exactly once')
    require(sum(e['method'] == 'bootstrap' and e['name'] == work_b for e in fixture.snapshot()['events']) == 1, 'reattach repeated bootstrap')
    app.work_a, app.work_b = work_a, work_b
    active_tab(app, work_a)
    return {'realXtermUnicode': True, 'tabsIsolated': True, 'nativeResize': True,
            'sameTokenSinceRecovery': True, 'noInputReplay': True, 'explicitSelectionRenew': True, 'closeDetachesOnly': True, 'bootstrapExactlyOnce': True}


def preview(app, fixture, config, screens):
    for upstream in screens:
        add_connection(app, 'screen', 'Screen ' + upstream.name, upstream.url, upstream.token)
    saved = app.screens()
    require(len(saved) == 2 and not any(u.events for u in screens), 'Screen catalog contacted upstream')
    raw = config.read_text(encoding='utf-8-sig')
    document = tomllib.loads(raw)
    require(document['schema_version'] == 6 and len(document['connections']) == 1 and len(document['desktops']) == 2, 'Screen persistence lost Host')
    require(all(d.get('token_ciphertext') for d in document['desktops']) and all(u.token not in raw for u in screens), 'Screen DPAPI ciphertext missing or plaintext leaked')
    # Real restart reads persisted DPAPI Screen tokens.
    app.close(); app.launch(config)
    require(app.screens() == saved, 'Screen metadata changed across restart')
    app.manage()
    first = saved[0]
    row_action(app, first['id'], 'edit').click()
    require(app.node('credential').get_attribute('value') == '', 'edit read back Screen token')
    app.fill('name', first['name'] + ' edited')
    app.click('儲存', '[data-testid=runtime-host-form] button')
    wait_toast(app, '儲存成功')
    app.wait(lambda: next(d for d in app.screens() if d['id'] == first['id'])['revision'] == first['revision'] + 1)
    app.wait(lambda: not app.find('[data-testid=runtime-host-form]'))
    test_connection(app, first['id'])
    profile = app.profiles()[0]
    work_a = create_shell(app, fixture, profile)
    work_b = create_shell(app, fixture, profile)
    app.work_a, app.work_b = work_a, work_b
    active_tab(app, work_a)
    saved = app.screens()
    by_name = {d['name'].split()[1]: d for d in saved}
    def choose(upstream):
        app.node('desktop-toggle').click()
        app.node('screen-picker')
        app.node('choose-screen-' + by_name[upstream.name]['id']).click()
        expected = 'data:image/png;base64,' + __import__('base64').b64encode(upstream.image).decode()
        app.wait(lambda: app.rendered(expected), 30)
        require(not any(e.is_displayed() for e in app.find('[data-testid=screen-picker]')), 'Screen picker remained open')
        require(any(e['method'] == 'tools/call' for e in upstream.events), 'direct native MCP screenshot absent')
        return expected
    choose(screens[0])
    image_fits = app.driver.execute_script("const p=document.querySelector('.desktop-preview').getBoundingClientRect(),i=document.querySelector('img.shot').getBoundingClientRect();return i.top>=p.top && i.bottom<=p.bottom && i.left>=p.left && i.right<=p.right;")
    require(image_fits, 'desktop image is clipped outside its sidebar preview')
    app.driver.save_screenshot(str(app.run / 'workspace-screen.png'))
    def screenshot_calls():
        return sum(event['method'] == 'tools/call' for event in screens[0].events)

    count = screenshot_calls()
    app.wait(lambda: screenshot_calls() > count, 40)
    first_tick = time.monotonic()
    count = screenshot_calls()
    rendered_before_tick = app.shots()
    app.wait(lambda: screenshot_calls() > count, 40)
    elapsed = time.monotonic() - first_tick
    require(27 <= elapsed <= 35, 'automatic screenshot interval differs from 30 seconds')
    app.wait(lambda: app.shots() > rendered_before_tick and app.rendered(), 25)
    before = app.shots()
    before_creates = sum(e['method'] == 'POST' and e.get('action') is None for e in fixture.snapshot()['events'])
    app.click('⟳ 更新', '.preview button')
    app.wait(lambda: app.shots() > before and app.rendered(), 25)
    require(sum(e['method'] == 'POST' and e.get('action') is None for e in fixture.snapshot()['events']) == before_creates, 'direct screenshot created a Runtime Shell')
    active_tab(app, work_b)
    require(not app.rendered(), 'Screen image crossed tabs')
    active_tab(app, work_a)
    choose(screens[1])
    app.node('desktop-toggle').click(); app.node('clear-screen').click()
    app.wait(lambda: not app.find('img.shot'))
    app.wait(lambda: all(not u.sessions for u in screens))
    tools_helpers = {e['name'] for e in fixture.snapshot()['events'] if e['method'] == 'tools-control'}
    app.wait(lambda: not tools_helpers.intersection(fixture.snapshot()['sessions']))
    state = fixture.snapshot()
    owned_created = sorted(e['name'] for e in state['events'] if e['method'] == 'POST' and e.get('action') is None and e['name'] in tools_helpers)
    owned_deleted = sorted(e['name'] for e in state['events'] if e['method'] == 'DELETE' and e['name'] in tools_helpers)
    require(owned_created == owned_deleted and owned_created, 'owned configure Shell cleanup mismatch')
    require(any(e['method'] == 'tools-control' and e['action'] == 'configure' for e in state['events']), 'READY configure handshake absent')
    require(any(e['method'] == 'tools-control' and e['action'] == 'clear' for e in state['events']), 'clear handshake absent')
    work = [v for n, v in state['sessions'].items() if n.startswith('th2-')]
    require(all('instance_bridge.py' not in v['input'] and 'ARTTERM_TOOLS' not in v['input'] for v in work), 'tools configuration polluted work Shell')
    app.terminal('AFTER_SCREEN' + Keys.ENTER)
    app.wait(lambda: app.contains(work_a, 'AFTER_SCREEN'))
    # Runtime explicit exit closes the matching tab, retaining its peer.
    fixture.finish(work_b)
    app.wait(lambda: not any(e.text == label(work_b) for e in app.find('.tab .name')))
    require(any(e.text == label(work_a) for e in app.find('.tab .name')), 'exit closed unrelated tab')
    app.manage()
    for desktop in app.screens():
        row_action(app, desktop['id'], 'delete').click()
        app.node('confirm-delete').click()
        app.wait(lambda: all(d['id'] != desktop['id'] for d in app.screens()))
    app.close(); app.launch(config)
    require(app.screens() == [] and len(app.profiles()) == 1, 'Screen delete/restart lost Host or restored Screen')
    return {'screenDpapiCrudRestart': True, 'directJsonAndSseDecoded': True, 'twoScreensSwitchClear': True,
            'tabImageIsolation': True, 'workShellIsolated': True, 'readyConfigureClear': True,
            'noAiAdapterClaim': True, 'ownedConfigureShellsDeleted': len(owned_deleted), 'noRuntimeScreenshotShell': True, 'exit4004ClosesOnlyMatchingTab': True,
            'historyPanel': 'NOT_RUN: real Host tmux paging/ACK/keep/close requires manual handoff',
            'automatic30SecondCapture': True}


def import_file(app, exported, password):
    app.picker(lambda: app.node('transfer-pick').click(), exported)
    app.fill('transfer-password', password)
    app.click('解鎖並預覽', '.runtime-transfer button')


def transfer(app, fixture, config, destination, exported):
    password = secrets.token_urlsafe(24)
    app.manage()
    app.node('runtime-export').click()
    host = app.profiles()[0]
    app.wait(lambda: app.find('.runtime-transfer input[value="host:' + host['id'] + '"]'))[0].click()
    app.fill('transfer-password', password)
    app.fill('transfer-confirm', password)
    app.picker(lambda: app.click('選擇位置並儲存', '.runtime-transfer button'), exported)
    app.wait(lambda: exported.exists() and '連線檔案已儲存' in app.node('runtime-transfer').text)
    raw = exported.read_text()
    require(json.loads(raw)['mode'] == 'encrypted' and fixture.credential not in raw and fixture.origin not in raw, 'transfer not fully encrypted')
    app.close()
    app.launch(destination)
    app.manage()
    app.node('runtime-import').click()
    import_file(app, exported, 'wrong-password')
    app.wait(lambda: '密碼錯誤或檔案已損壞' in app.node('runtime-transfer').text, 30)
    require(not destination.exists() and app.profiles() == [], 'wrong password modified destination')
    import_file(app, exported, password)
    app.node('transfer-apply').click()
    app.wait(lambda: len(app.profiles()) == 1, 30)
    restored = app.profiles()[0]
    original = tomllib.loads(config.read_text(encoding='utf-8-sig'))['connections'][0]
    require(restored['id'] != original['id'] and restored['credentialPresent'], 'import did not create local credential identity')
    app.click('返回管理', '.runtime-transfer button')
    test_connection(app, restored['id'])
    app.node('runtime-import').click()
    before = destination.read_bytes()
    import_file(app, exported, password)
    checkbox = app.wait(lambda: app.find('.preview-list input[type=checkbox]'))[0]
    require(not checkbox.is_selected() and not app.node('transfer-apply').is_enabled(), 'duplicate did not default to skip')
    require(destination.read_bytes() == before, 'preview default skip wrote destination')
    checkbox.click()
    app.node('transfer-apply').click()
    app.wait(lambda: app.profiles()[0]['revision'] == restored['revision'] + 1, 30)
    app.close()
    app.launch(destination)
    app.manage()
    test_connection(app, restored['id'])
    require(app.profiles()[0]['id'] == restored['id'], 'updated import identity did not persist')
    app.close()
    password = ''
    return {'encryptedNativeExport': True, 'ownedNativePicker': True, 'wrongPasswordNoWrite': True,
            'importAndDpapiRestart': True, 'duplicateDefaultSkip': True, 'explicitUpdatePersists': True}


def screen_transfer(app, fixture, source, run, upstream):
    password = secrets.token_urlsafe(24)
    screen_file, mixed_file = run / 'screen-only.json', run / 'mixed-connections.json'
    app.launch(source)
    original_screen = add_connection(app, 'screen', 'Portable Screen', upstream.url, upstream.token)
    for mixed, path in [(False, screen_file), (True, mixed_file)]:
        app.manage()
        app.node('runtime-export').click()
        app.wait(lambda: app.find('.runtime-transfer input[value="screen:' + original_screen['id'] + '"]'))[0].click()
        if mixed:
            host = app.profiles()[0]
            app.find('.runtime-transfer input[value="host:' + host['id'] + '"]')[0].click()
        app.fill('transfer-password', password)
        app.fill('transfer-confirm', password)
        app.picker(lambda: app.click('選擇位置並儲存', '.runtime-transfer button'), path)
        app.wait(lambda: path.exists() and '連線檔案已儲存' in app.node('runtime-transfer').text)
        raw = path.read_text()
        require(json.loads(raw)['version'] == 2 and json.loads(raw)['mode'] == 'encrypted', 'Screen export must use encrypted v2')
        require(upstream.token not in raw and upstream.url not in raw and fixture.credential not in raw, 'portable secrets or metadata leaked')
        app.click('返回管理', '.runtime-transfer button')
    app.close()
    destination = run / 'mixed-import.toml'
    app.launch(destination); app.manage(); app.node('runtime-import').click()
    import_file(app, mixed_file, password); app.node('transfer-apply').click()
    app.wait(lambda: len(app.profiles()) == 1 and len(app.screens()) == 1, 30)
    restored = app.screens()[0]
    require(restored['id'] != original_screen['id'] and restored['revision'] == 1 and restored['tokenPresent'], 'Screen destination identity was not regenerated')
    require(restored['mcpUrl'] == upstream.url and restored['name'] == original_screen['name'], 'Screen metadata did not restore')
    raw = destination.read_text(encoding='utf-8-sig')
    document = tomllib.loads(raw)
    require(document['schema_version'] == 6 and document['desktops'][0]['token_ciphertext'] and upstream.token not in raw, 'Screen DPAPI destination persistence missing')
    app.close(); app.launch(destination); app.manage()
    require(app.screens() == [restored] and len(app.profiles()) == 1, 'mixed restart lost saved catalog')
    test_connection(app, restored['id'])
    app.manage(); app.node('runtime-import').click()
    import_file(app, mixed_file, password)
    choices = app.wait(lambda: app.find('.preview-list input[type=checkbox]'))
    require(len(choices) == 2 and all(not c.is_selected() for c in choices) and not app.node('transfer-apply').is_enabled(), 'mixed duplicates must default skip')
    before_host = app.profiles()[0]
    choices[-1].click(); app.node('transfer-apply').click()
    app.wait(lambda: app.screens()[0]['revision'] == restored['revision'] + 1, 30)
    require(app.screens()[0]['id'] == restored['id'] and app.profiles()[0] == before_host, 'Screen update changed unrelated Host or identity')
    app.close()
    screen_destination = run / 'screen-only-import.toml'
    app.launch(screen_destination); app.manage(); app.node('runtime-import').click()
    import_file(app, screen_file, password); app.node('transfer-apply').click()
    app.wait(lambda: app.profiles() == [] and len(app.screens()) == 1, 30)
    app.click('返回管理', '.runtime-transfer button')
    require(app.node('runtime-export').is_enabled(), 'Screen-only device cannot open export')
    app.node('runtime-export').click()
    app.wait(lambda: len(app.find('.runtime-transfer fieldset input[type=checkbox]')) == 1)
    app.close()
    password = ''
    return {'screenOnlyAndMixedNativeFiles': True, 'passwordEncryptedV2': True, 'nativePickers': True,
            'destinationScreenDpapiAndRestart': True, 'importedTokenAuthenticatesMcp': True,
            'duplicateScreensSkipThenExplicitUpdate': True, 'screenOnlyDeviceExportReachable': True}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--exe', required=True, type=Path)
    parser.add_argument('--driver', required=True, type=Path)
    parser.add_argument('--output-root', default=ROOT / 'target/windows-regression', type=Path)
    args = parser.parse_args()
    run = safe_output(args.output_root) / ('run-' + uuid.uuid4().hex)
    run.mkdir()
    result = {'passed': False, 'actualWindowsExe': False, 'mockedIpcReplies': False, 'mockedUpstream': True, 'realAiCli': False, 'manualNotRun': ['real Host history paging/ACK/keep/close', 'real upstream AI adapter/tools/broker'], 'scenarios': {}, 'cleanup': {}}
    fixture = app = None
    screens = []
    stage = 'preflight'
    try:
        require(os.name == 'nt', 'Windows native E2E requires Windows')
        exe, driver = args.exe.resolve(strict=True), args.driver.resolve(strict=True)
        result['actualWindowsExe'] = True
        result['exeSha256'] = sha(exe)
        source_files = sorted([*ROOT.glob('crates/art-term-core/src/**/*.rs'), *ROOT.glob('crates/art-term-gui/src/**/*.rs'),
                               *ROOT.glob('apps/client/src/**/*'), *Path(__file__).parent.glob('*')])
        result['sourceHashes'] = {str(p.relative_to(ROOT)).replace('\\', '/'): sha(p) for p in source_files if p.is_file()}
        version = subprocess.run([str(driver), '--version'], capture_output=True, text=True, timeout=10, creationflags=HIDDEN)
        require(version.returncode == 0 and re.search(r'\d+\.\d+\.\d+\.\d+', version.stdout), 'EdgeDriver version unavailable')
        result['driverVersion'] = version.stdout.strip()
        fixture = Fixture(run)
        screens = [McpFixture('A'), McpFixture('B', sse=True)]
        app = App(exe, driver, run, fixture)
        app.launch(run / 'navigation-probe.toml')
        original = app.driver.current_url
        require(original.startswith('http://tauri.localhost/'), 'Windows app origin is unexpected')
        app.driver.execute_script("window.location.assign('about:blank')")
        time.sleep(0.5)
        require(app.driver.current_url == original, 'top-level navigation left the application origin')
        app.close()
        config, destination = run / 'connections.toml', run / 'imported.toml'
        for name, function in [('crud', lambda: crud(app, fixture, config)),
                               ('terminal', lambda: terminal(app, fixture)),
                               ('inline-scroll', lambda: inline_scroll(app, fixture)),
                               ('screens', lambda: preview(app, fixture, config, screens)),
                               ('transfer', lambda: transfer(app, fixture, config, destination, run / 'transfer.json')),
                               ('screen-transfer', lambda: screen_transfer(app, fixture, config, run, screens[0]))]:
            stage = name
            outcome = function()
            result['scenarios'][name] = {'passed': True, 'checks': outcome}
            print('PASS ' + name, flush=True)
        result['webview'] = app.metadata
        require(re.search(r'\d+\.\d+\.\d+\.\d+', result['driverVersion'])[0].split('.')[:3] == app.metadata['browserVersion'].split('.')[:3], 'EdgeDriver/WebView2 version mismatch')
        result['passed'] = True
    except Exception as error:
        result['failure'] = {'stage': stage, 'type': type(error).__name__}
        # Only our own fixed RuntimeError text; Selenium messages can include arguments/secrets.
        if type(error) is RuntimeError:
            result['failure']['code'] = str(error)
        result['scenarios'].setdefault(stage, {'passed': False})
        if app and app.driver:
            try:
                app.driver.save_screenshot(str(run / 'failure.png'))
            except Exception:
                pass
    finally:
        for upstream in screens:
            try:
                upstream.close()
            except Exception:
                result['passed'] = False
                result['cleanup']['mcpFailure'] = True
        if app:
            try:
                app.close()
                result['cleanup']['app'] = app.cleanups
            except Exception as error:
                result['cleanup']['appFailure'] = type(error).__name__
                result['passed'] = False
        if fixture:
            try:
                state = fixture.snapshot()
                result['fixtureSummary'] = {'sessions': {n: {k: v for k, v in s.items() if k != 'input'} for n, s in state['sessions'].items()},
                                            'events': state['events'], 'pngBytes': state['pngBytes']}
                require(not any(e['method'] == 'DELETE' and not e['name'].startswith('mcshot-') for e in state['events']), 'work Shell was deleted')
            except Exception as error:
                result['cleanup']['ledgerFailure'] = type(error).__name__
                result['passed'] = False
            try:
                fixture.close()
                result['cleanup']['fixtureStopped'] = True
            except Exception as error:
                result['cleanup']['fixtureFailure'] = type(error).__name__
                result['passed'] = False
        (run / 'result.json').write_text(json.dumps(result, indent=2), encoding='utf-8')
    print(json.dumps({'passed': result['passed'], 'scenariosPassed': sum(s.get('passed', False) for s in result['scenarios'].values()),
                      'result': str(run / 'result.json')}), flush=True)
    return 0 if result['passed'] else 1


if __name__ == '__main__':
    raise SystemExit(main())
