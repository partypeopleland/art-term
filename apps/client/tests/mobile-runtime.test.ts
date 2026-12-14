import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { mount } from '@vue/test-utils'
import { nextTick } from 'vue'
import MobileApp from '../src/mobile/MobileApp.vue'
import { createMobileInput } from '../src/mobile/input'
import type { AppController } from '../src/shared/state/controller'
import type { RuntimeHostDto } from '../src/shared/transport/types'
import { FakeMobileTransport, makeCatalogTarget, makeGroup } from './mobile.fake'
import { FakeTerm, deferred } from './fake'

const profile: RuntimeHostDto = { id: 'profile-safe', revision: 7, name: 'Fixture Runtime', baseUrl: 'https://runtime.example.test', credentialPresent: true }
const target = { ...makeCatalogTarget('runtime-issued-safe', profile.id, 'shell-one', '', 'host'), phase: 'attached' }
const group = makeGroup(profile.id, [target], profile.name)
class RuntimeMobile extends FakeMobileTransport {
  runtimeHosts = vi.fn(async () => [profile])
  runtimeSaveHost = vi.fn(async () => profile)
  runtimeDeleteHost = vi.fn(async () => {})
  runtimeTestHost = vi.fn()
  runtimeSessions = vi.fn(async () => group)
  runtimeCreateSession = vi.fn(async () => target)
  runtimeCreateHistorySession = vi.fn(async () => target)
  runtimeAck = vi.fn(async (_id: string, _batch: number, _generation: number) => {})
  runtimeRecover = vi.fn(async (_id: string) => {})
}
const wrappers: ReturnType<typeof mount>[] = []
async function flush() { for (let i = 0; i < 50; i++) { await Promise.resolve(); await nextTick() } }
function visibility(hidden: boolean) {
  Object.defineProperty(document, 'hidden', { configurable: true, value: hidden })
  Object.defineProperty(document, 'visibilityState', { configurable: true, value: hidden ? 'hidden' : 'visible' })
  document.dispatchEvent(new Event('visibilitychange'))
}
function setup() {
  const transport = new RuntimeMobile()
  const terms: FakeTerm[] = []
  const wrapper = mount(MobileApp, { props: { transport, terminalFactory: () => { const term = new FakeTerm(); terms.push(term); return term }, controllerOptions: { idlePollMs: 0 } }, attachTo: document.body })
  wrappers.push(wrapper)
  return { wrapper, transport, terms, controller: (wrapper.vm as unknown as { controller: AppController }).controller }
}
async function button(wrapper: ReturnType<typeof mount>, label: string) {
  const found = wrapper.findAll('button').find(node => node.text() === label)
  expect(found).toBeDefined(); await found!.trigger('click'); await flush()
}
beforeEach(() => {
  visibility(false)
  vi.spyOn(window, 'confirm').mockReturnValue(true)
  vi.stubGlobal('ResizeObserver', class { observe() {} unobserve() {} disconnect() {} })
})
afterEach(() => { for (const wrapper of wrappers.splice(0)) wrapper.unmount(); visibility(false); vi.restoreAllMocks() })

describe('mobile shared runtime settings and Shell routing', () => {
  it('uses the same homepage for brand navigation and horizontal swipes through Main and Connect', async () => {
    const { wrapper } = setup(); await flush()
    Object.defineProperty(wrapper.element, 'clientWidth', { value: 400 })
    const swipe = async (selector: string, from: number, to: number) => {
      for (const [type, x] of [['pointerdown', from], ['pointermove', to], ['pointerup', to]] as const) {
        const event = new MouseEvent(type, { bubbles: true, button: 0, clientX: x, clientY: 120 })
        Object.defineProperties(event, { pointerId: { value: 1 }, isPrimary: { value: true } })
        wrapper.get(selector).element.dispatchEvent(event)
        await nextTick()
      }
      await new Promise(resolve => setTimeout(resolve, 320)); await flush()
    }
    await swipe('.home-surface', 100, 300)
    expect(wrapper.get('.software-home-page').isVisible()).toBe(true)
    expect(wrapper.get('.fixed-brand').classes()).toContain('active')
    expect(wrapper.get('.home-surface').isVisible()).toBe(false)
    await swipe('.software-home-page', 300, 100)
    expect(wrapper.get('.home-surface').isVisible()).toBe(true)
    await swipe('.home-surface', 300, 100)
    expect(wrapper.get('#terminal-panel').isVisible()).toBe(true)
    await swipe('.term-page', 300, 100)
    expect(wrapper.get('.global-settings-page').isVisible()).toBe(true)
    expect(wrapper.get('.workspace-progress-indicator').attributes('style')).toContain('translateX(300%)')
    await swipe('.global-settings-page', 100, 300)
    expect(wrapper.get('#terminal-panel').isVisible()).toBe(true)
    await new Promise(resolve => setTimeout(resolve, 260))
    await wrapper.get('.fixed-brand').trigger('click')
    await new Promise(resolve => setTimeout(resolve, 320)); await flush()
    expect(wrapper.get('.software-home-page').isVisible()).toBe(true)
    expect(wrapper.get('.workspace-progress-indicator').attributes('style')).toContain('translateX(0%)')
  })
  it('makes settings the fourth swipe page from the gear and ScreenPicker entries', async () => {
    const { wrapper, transport, controller } = setup(); await flush()
    await wrapper.get('.attach-button').trigger('click'); await flush()
    expect(controller.tabs).toHaveLength(1)
    await wrapper.get('[data-testid="desktop-toggle"]').trigger('click'); await flush()
    const settingsEntry = wrapper.findAll('button').find(node => node.text() === '連線設定')
    expect(settingsEntry).toBeDefined()
    await settingsEntry!.trigger('click')
    await new Promise(resolve => setTimeout(resolve, 260)); await flush()
    expect(wrapper.find('.screen-picker').exists()).toBe(false)
    expect(wrapper.get('.global-settings-page').isVisible()).toBe(true)
    expect(wrapper.get('.global-settings-page').attributes('style')).toContain('translateX(0)')
    expect(wrapper.get('.workspace-progress-indicator').attributes('style')).toContain('translateX(300%)')
    expect(wrapper.get('[data-testid="workspace-settings"]').classes()).toContain('current')
    await wrapper.get('[data-testid="terminal-to-list"]').trigger('click')
    await new Promise(resolve => setTimeout(resolve, 260)); await flush()
    expect(wrapper.get('.home-surface').isVisible()).toBe(true)
    await wrapper.get('.settings-trigger').trigger('click')
    await new Promise(resolve => setTimeout(resolve, 260)); await flush()
    expect(wrapper.get('.global-settings-page').isVisible()).toBe(true)
    expect(transport.openCalls).toHaveLength(1)
  })
  it('opens listed attached Shell only after explicit takeover, retaining shared session/terminal and historical ACK', async () => {
    const { wrapper, transport, terms, controller } = setup(); await flush()
    // Home lists are read-only until the explicit attached-Shell action.
    expect(wrapper.get('.attach-button').text()).toContain('接管')
    expect(transport.runtimeSessions).toHaveBeenCalledExactlyOnceWith(profile.id, 7)
    expect(transport.openCalls).toEqual([]); expect(transport.runtimeCreateSession).not.toHaveBeenCalled()
    await wrapper.get('.attach-button').trigger('click'); await flush()
    expect(transport.openCalls).toHaveLength(1); expect(transport.openCalls[0].targetId).toBe(target.id)
    expect(wrapper.find('.runtime-hosts').exists()).toBe(false)
    const tab = controller.tabs[0], session = tab.sessionId!
    const write = vi.spyOn(terms[0], 'write')
    terms[0].holdWrites = true
    transport.feed(session, { bytes: [], exitCode: null, runtime: { batchId: 17, localGeneration: 9, events: [{ kind: 'bytes', bytes: [65], start: 0, end: 1, historical: true }] } })
    await flush(); expect(write).toHaveBeenCalledWith(Uint8Array.from([65]), true); expect(transport.runtimeAck).not.toHaveBeenCalled()
    terms[0].releaseWrites(); await flush()
    expect(transport.runtimeAck).toHaveBeenCalledExactlyOnceWith(session, 17, 9)
    visibility(true); await flush()
    transport.feed(session, { bytes: [], exitCode: null, runtime: { batchId: 0, localGeneration: 9, events: [], ended: 'transport' } }); await flush()
    expect(transport.runtimeRecover).not.toHaveBeenCalled()
    visibility(false); await flush()
    expect(transport.runtimeRecover).toHaveBeenCalledExactlyOnceWith(session)
    expect(tab.sessionId).toBe(session); expect(terms).toHaveLength(1); expect(terms[0].resetCount).toBe(0)
    expect(transport.openCalls).toHaveLength(1); expect(transport.sessions.get(session)!.writes).toEqual([])
  })

  it('masks credentials, clears the actual input before awaiting save and discards stale completion after background', async () => {
    const { wrapper, transport } = setup(); await flush()
    await wrapper.get('.settings-trigger').trigger('click'); await flush()
    await wrapper.get('[data-testid=runtime-create]').trigger('click')
    await wrapper.get('[data-testid="name"]').setValue('新主機')
    await wrapper.get('[data-testid="base-url"]').setValue('https://runtime.example.test')
    const credential = wrapper.get('[data-testid="credential"]')
    expect(credential.attributes('type')).toBe('password')
    await credential.setValue('fixture-only-secret')
    const pending = deferred<RuntimeHostDto>(); transport.runtimeSaveHost.mockReturnValueOnce(pending.promise)
    await wrapper.get('.runtime-hosts form').trigger('submit')
    expect((credential.element as HTMLInputElement).value).toBe('')
    visibility(true); await flush(); expect(wrapper.find('.runtime-hosts').exists()).toBe(false)
    visibility(false); pending.resolve(profile); await flush()
    expect(wrapper.find('.runtime-hosts').exists()).toBe(false)
    await wrapper.get('.settings-trigger').trigger('click'); await flush()
    expect(wrapper.find('[data-testid=credential]').exists()).toBe(false)
    await wrapper.get('[data-testid=runtime-create]').trigger('click')
    expect((wrapper.get('[data-testid="credential"]').element as HTMLInputElement).value).toBe('')
    expect(transport.openCalls).toEqual([]); expect(transport.runtimeCreateSession).not.toHaveBeenCalled()
  })

  it('discards successful inline create completion after navigating to settings', async () => {
    const { wrapper, transport } = setup(); await flush()
    const pending = deferred<typeof target>(); transport.runtimeCreateHistorySession.mockReturnValueOnce(pending.promise)
    await wrapper.get('.new-connection').trigger('click')
    await wrapper.get('.settings-trigger').trigger('click'); await flush()
    pending.resolve(target); await flush()
    expect(transport.runtimeCreateHistorySession).toHaveBeenCalledExactlyOnceWith(profile.id, 7)
    expect(transport.openCalls).toEqual([])
  })

  it('clears actual terminal composition on visibility changes without replay', async () => {
    const { wrapper, transport, terms, controller } = setup(); await flush()
    await wrapper.get('.attach-button').trigger('click'); await flush()
    const terminal = wrapper.get('.term-host').element, session = controller.tabs[0].sessionId!
    terminal.dispatchEvent(new CompositionEvent('compositionstart')); terms[0].emitData('舊')
    visibility(true); await flush()
    expect(wrapper.find('[data-testid="composer"]').exists()).toBe(false)
    visibility(false); await flush()
    terminal.dispatchEvent(new CompositionEvent('compositionend', { data: '舊組字' })); terms[0].emitData('舊組字'); await flush()
    expect(transport.sessions.get(session)!.writes).toEqual([])
    terminal.dispatchEvent(new CompositionEvent('compositionstart')); terms[0].emitData('新')
    terminal.dispatchEvent(new CompositionEvent('compositionend', { data: '新組字' })); terms[0].emitData('新組字'); await flush()
    expect(transport.sessions.get(session)!.writes.map(bytes => new TextDecoder().decode(Uint8Array.from(bytes)))).toEqual(['新組字'])
    expect(transport.openCalls).toHaveLength(1)
  })
})

describe('background composition cancellation', () => {
  it('discards hidden fragments and late compositionend/echo after resume, then accepts a fresh composition', () => {
    const input = createMobileInput(), real = new FakeTerm(), el = document.createElement('div')
    const wrapped = input.wrap(el, real), received: string[] = []
    wrapped.onData(text => received.push(text)); input.toggleCtrl()
    el.dispatchEvent(new CompositionEvent('compositionstart')); real.emitData('舊')
    input.setSuspended(true); expect(input.ctrlLatch.value).toBe(false); real.emitData('背景')
    input.setSuspended(false)
    el.dispatchEvent(new KeyboardEvent('keydown', { key: 'x' })); real.emitData('舊 callback')
    el.dispatchEvent(new CompositionEvent('compositionend', { data: '舊輸入' })); real.emitData('舊輸入')
    expect(received).toEqual([])
    el.dispatchEvent(new CompositionEvent('compositionstart')); real.emitData('新')
    el.dispatchEvent(new CompositionEvent('compositionend', { data: '新輸入' })); real.emitData('新輸入')
    expect(received).toEqual(['新輸入']); wrapped.dispose()
  })
  it('forwards historical flag and suppresses callbacks after disposal', async () => {
    const input = createMobileInput(), real = new FakeTerm(), el = document.createElement('div')
    const wrapped = input.wrap(el, real), write = vi.spyOn(real, 'write'), callback = vi.fn()
    wrapped.onData(callback); await wrapped.write(Uint8Array.from([65]), true)
    expect(write).toHaveBeenCalledWith(Uint8Array.from([65]), true)
    wrapped.dispose(); input.setSuspended(true); input.setSuspended(false); real.emitData('late')
    expect(callback).not.toHaveBeenCalled()
  })
})
