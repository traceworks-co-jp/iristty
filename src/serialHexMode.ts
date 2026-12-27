import type { TabDescriptor } from "./types/session";

export function toggleSerialHexMode(
  tabs: TabDescriptor[],
  tabId: string,
  sessionId: string,
): TabDescriptor[] {
  const index = tabs.findIndex((tab) =>
    tab.tabId === tabId &&
    tab.backendSessionId === sessionId &&
    tab.status === "ready" &&
    tab.target.kind === "serial"
  );
  if (index === -1) return tabs;

  const next = tabs.slice();
  next[index] = { ...tabs[index], hexMode: !tabs[index].hexMode };
  return next;
}
