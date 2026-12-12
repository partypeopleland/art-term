import type { TabState } from '../shared/state/controller'
import { encodeTerminalPaste } from '../shared/terminal/paste'

interface DesktopClipboardDeps {
  activeTab(): TabState | null
  readText(): Promise<string>
  writeText(text: string): Promise<void>
  send(tab: TabState, text: string): void
  notice(message: string): void
}

/** Clipboard handling is intentionally scoped to the Windows terminal UI. */
export function createDesktopClipboard(deps: DesktopClipboardDeps) {
  const lastAutoCopy = new WeakMap<TabState, string>()
  const isLive = (tab: TabState | null): tab is TabState =>
    !!tab && !tab.closed && tab.status === 'live' && !!tab.sessionId && !!tab.term

  async function copy(tab: TabState): Promise<void> {
    const text = tab.term?.getSelection?.() ?? ''
    if (!text) return
    try {
      await deps.writeText(text)
      if (isLive(tab) && deps.activeTab() === tab) deps.notice('已複製')
    } catch {
      lastAutoCopy.delete(tab)
      deps.notice('無法複製到剪貼簿')
    }
  }

  async function selectionFinished(tab: TabState): Promise<void> {
    if (!isLive(tab) || deps.activeTab() !== tab) return
    const text = tab.term!.getSelection?.() ?? ''
    if (!text) { lastAutoCopy.delete(tab); return }
    if (lastAutoCopy.get(tab) === text) return
    lastAutoCopy.set(tab, text)
    await copy(tab)
  }

  async function paste(tab: TabState): Promise<void> {
    let text: string
    try { text = await deps.readText() }
    catch { deps.notice('無法讀取剪貼簿'); return }
    sendPaste(tab, text)
  }

  function sendPaste(tab: TabState, text: string): void {
    if (!text || !isLive(tab) || deps.activeTab() !== tab) return
    const encoded = encodeTerminalPaste(text, tab.term!.bracketedPasteMode?.() ?? false)
    if (encoded === null) {
      deps.notice('剪貼簿含無法安全貼上的控制字元')
      return
    }
    deps.send(tab, encoded)
  }

  function handlePaste(event: ClipboardEvent): void {
    event.preventDefault()
    event.stopImmediatePropagation()
    const tab = deps.activeTab()
    if (isLive(tab)) sendPaste(tab, event.clipboardData?.getData('text/plain') ?? '')
  }

  function handleKey(event: KeyboardEvent): boolean {
    if (event.type !== 'keydown' || event.metaKey || event.shiftKey) return false
    const tab = deps.activeTab()
    if (!isLive(tab)) return false
    if (event.ctrlKey && !event.altKey && event.code === 'KeyC') {
      event.preventDefault()
      event.stopPropagation()
      deps.send(tab, '\x03')
      return true
    }
    if (!event.altKey || event.ctrlKey || (event.code !== 'KeyC' && event.code !== 'KeyV')) return false
    event.preventDefault()
    event.stopPropagation()
    if (event.code === 'KeyC') void copy(tab)
    else void paste(tab)
    return true
  }

  return { handleKey, handlePaste, selectionFinished }
}
