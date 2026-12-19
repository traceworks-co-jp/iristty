export interface ClipboardReadFailure {
  reason: "unavailable" | "empty" | "noText" | "failed";
  detail?: string;
}

type ClipboardReadResult =
  | { ok: true; text: string }
  | { ok: false; error: ClipboardReadFailure };

export function allowTerminalKeyEvent(
  event: Pick<KeyboardEvent, "key" | "ctrlKey" | "metaKey" | "altKey" | "shiftKey">,
): boolean {
  if (event.altKey) return true;
  const paste = (event.key.toLowerCase() === "v" && (event.ctrlKey || event.metaKey)) ||
    (event.key === "Insert" && event.shiftKey && !event.ctrlKey && !event.metaKey);
  return !paste;
}

export function readTerminalClipboard(
  clipboard: Pick<DataTransfer, "getData" | "types"> | null,
): ClipboardReadResult {
  if (!clipboard) return { ok: false, error: { reason: "unavailable" } };
  try {
    const text = clipboard.getData("text/plain");
    if (text.length > 0) return { ok: true, text };
    return { ok: false, error: { reason: clipboard.types.includes("text/plain") ? "empty" : "noText" } };
  } catch (error: unknown) {
    return {
      ok: false,
      error: { reason: "failed", detail: error instanceof Error ? error.message : String(error) },
    };
  }
}
