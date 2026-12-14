/** Encode clipboard text separately from deliberate terminal key input. */
export function encodeTerminalPaste(text: string, bracketed: boolean): string | null {
  if (/[\u0000-\u0008\u000b\u000c\u000e-\u001f\u007f-\u009f]/u.test(text)) return null
  if (!/[\r\n\t]/.test(text)) return text
  if (bracketed) return `\x1b[200~${text}\x1b[201~`
  // Readline treats Ctrl+V as quoted-insert.
  return text.replace(/[\r\n\t]/g, char => '\x16' + char)
}
