import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { useTranslation } from "react-i18next";
import { LogSearchDrawer } from "./components/LogSearchDrawer";
import { SerialConnectModal } from "./components/SerialConnectModal";
import { SshConnectModal } from "./components/SshConnectModal";
import { TerminalPane } from "./components/TerminalPane";
import { PortForwardDrawer } from "./components/PortForwardDrawer";
import { SftpSidebar } from "./components/SftpSidebar";
import { toggleSerialHexMode } from "./serialHexMode";
import type {
  EnvironmentTag,
  PendingHostKeyPrompt,
  SerialConnectionDraft,
  SshConnectionDraft,
  TabDescriptor,
} from "./types/session";

interface RuntimeInfo {
  version: string;
  portableMode: boolean;
  dataDir: string;
}

let nextTabCounter = 1;
const SIDEBAR_MIN = 200;
const SIDEBAR_MAX = 640;
const SIDEBAR_DEFAULT = 260;

function createLocalTab(label: string): TabDescriptor {
  const id = `tab-${nextTabCounter++}`;
  return {
    tabId: id,
    title: label,
    environment: "local",
    target: { kind: "local" },
    backendSessionId: null,
    hexMode: false,
    status: "connecting",
    errorMessage: null,
    pendingHostKey: null,
    cols: 120,
    rows: 32,
  };
}

export function App() {
  const { t, i18n } = useTranslation();
  const [tabs, setTabs] = useState<TabDescriptor[]>(() => [
    createLocalTab("Local PowerShell"),
  ]);
  const [activeTabId, setActiveTabId] = useState<string>(() => tabs[0]?.tabId ?? "");
  const [filterText, setFilterText] = useState("");
  const [sshModalOpen, setSshModalOpen] = useState(false);
  const [serialModalOpen, setSerialModalOpen] = useState(false);
  const [logDrawerOpen, setLogDrawerOpen] = useState(false);
  const [forwardSessionId, setForwardSessionId] = useState<string | null>(null);
  const [runtime, setRuntime] = useState<RuntimeInfo | null>(null);
  const [theme, setTheme] = useState<"dark" | "high-contrast-dark">("dark");
  const [bundleNotice, setBundleNotice] = useState<string | null>(null);
  const sessionClosers = useRef(new Map<string, () => Promise<void>>());
  const dirtySftpTabs = useRef(new Set<string>());
  const tabActions = useRef(new Set<string>());
  const [pendingTabIds, setPendingTabIds] = useState<Set<string>>(new Set());
  const [profileUseError, setProfileUseError] = useState<{ id: string; error: string } | null>(null);
  const touchingProfiles = useRef(new Set<string>());
  const [touchingProfileIds, setTouchingProfileIds] = useState<Set<string>>(new Set());
  const [sidebarWidth, setSidebarWidth] = useState(SIDEBAR_DEFAULT);
  const [viewportWidth, setViewportWidth] = useState(window.innerWidth);
  const [sidebarError, setSidebarError] = useState<string | null>(null);
  const sidebarWidthRef = useRef(SIDEBAR_DEFAULT);
  const sidebarChanged = useRef(false);
  const sidebarDrag = useRef<{ x: number; width: number } | null>(null);
  const sidebarSaves = useRef(Promise.resolve());

  const updateSidebarWidth = (width: number, save: boolean) => {
    const value = Math.round(Math.max(SIDEBAR_MIN, Math.min(SIDEBAR_MAX, width)));
    sidebarChanged.current = true;
    sidebarWidthRef.current = value;
    setSidebarWidth(value);
    if (save) {
      sidebarSaves.current = sidebarSaves.current.then(async () => {
        try {
          await invoke("set_sidebar_width", { width: value });
          setSidebarError(null);
        } catch (error: unknown) {
          setSidebarError(String(error));
        }
      });
    }
  };

  useEffect(() => {
    let active = true;
    void invoke<number | null>("get_sidebar_width").then((value) => {
      if (active && value !== null && !sidebarChanged.current) {
        sidebarWidthRef.current = value;
        setSidebarWidth(value);
      }
    }).catch((error: unknown) => { if (active) setSidebarError(String(error)); });
    const resize = () => setViewportWidth(window.innerWidth);
    window.addEventListener("resize", resize);
    return () => { active = false; window.removeEventListener("resize", resize); };
  }, []);

  const visibleSidebarWidth = Math.min(sidebarWidth, Math.max(SIDEBAR_MIN, viewportWidth - SIDEBAR_MIN));

  const touchProfile = async (id: string) => {
    if (touchingProfiles.current.has(id)) return;
    touchingProfiles.current.add(id);
    setTouchingProfileIds(new Set(touchingProfiles.current));
    try {
      await invoke("touch_connection_profile", { id });
      setProfileUseError((previous) => previous?.id === id ? null : previous);
    } catch (err: unknown) {
      setProfileUseError({ id, error: String(err) });
    } finally {
      touchingProfiles.current.delete(id);
      setTouchingProfileIds(new Set(touchingProfiles.current));
    }
  };

  useEffect(() => {
    void invoke<RuntimeInfo>("get_runtime_info").then(setRuntime);
  }, []);

  const activeTab = useMemo(
    () => tabs.find((tab) => tab.tabId === activeTabId) ?? tabs[0] ?? null,
    [activeTabId, tabs]
  );
  const forwardTab = tabs.find((tab) => tab.backendSessionId === forwardSessionId &&
    tab.target.kind === "ssh" && tab.status === "ready");

  const visibleTabs = useMemo(() => {
    const q = filterText.trim().toLowerCase();
    if (!q) return tabs;
    return tabs.filter(
      (tab) =>
        tab.title.toLowerCase().includes(q) ||
        (tab.backendSessionId?.toLowerCase().includes(q) ?? false)
    );
  }, [filterText, tabs]);

  const handleSessionReady = useCallback(
    (tabId: string, sessionId: string, cols: number, rows: number) => {
      setTabs((prev) =>
        prev.map((tab) =>
          tab.tabId === tabId
            ? {
                ...tab,
                backendSessionId: sessionId,
                status: "ready",
                errorMessage: null,
                pendingHostKey: null,
                cols,
                rows,
              }
            : tab
        )
      );
    },
    []
  );

  const handleHostKeyRequired = useCallback(
    (tabId: string, prompt: PendingHostKeyPrompt) => {
      setTabs((prev) =>
        prev.map((tab) =>
          tab.tabId === tabId
            ? {
                ...tab,
                backendSessionId: null,
                status: "closed",
                pendingHostKey: prompt,
                errorMessage: null,
              }
            : tab
        )
      );
    },
    []
  );

  const handleDimensionsChange = useCallback((tabId: string, cols: number, rows: number) => {
    setTabs((prev) =>
      prev.map((tab) => (tab.tabId === tabId ? { ...tab, cols, rows } : tab))
    );
  }, []);

  const handleSessionClosed = useCallback((tabId: string, reason?: string | null) => {
    setTabs((prev) =>
      prev.map((tab) =>
        tab.tabId === tabId
          ? {
              ...tab,
              backendSessionId: null,
              status: reason ? "error" : "closed",
              errorMessage: reason ?? null,
            }
          : tab
      )
    );
  }, []);

  const handleSessionError = useCallback((tabId: string, message: string) => {
    setTabs((prev) =>
      prev.map((tab) =>
        tab.tabId === tabId
          ? { ...tab, status: "error", errorMessage: message }
          : tab
      )
    );
  }, []);

  const handleSessionStarting = useCallback((tabId: string, close: () => Promise<void>) => {
    sessionClosers.current.set(tabId, close);
  }, []);

  const handleSftpDirtyChange = useCallback((tabId: string, dirty: boolean) => {
    if (dirty) dirtySftpTabs.current.add(tabId);
    else dirtySftpTabs.current.delete(tabId);
  }, []);

  const closeExistingSession = async (tab: TabDescriptor): Promise<boolean> => {
    try {
      const close = sessionClosers.current.get(tab.tabId);
      if (close) {
        await close();
      } else if (tab.backendSessionId) {
        await invoke("close_session", { sessionId: tab.backendSessionId });
      }
      return true;
    } catch (err: unknown) {
      handleSessionError(tab.tabId, t("sessionCloseFailed", { error: String(err) }));
      return false;
    }
  };

  const runTabAction = async (tabId: string, action: () => Promise<void>) => {
    if (tabActions.current.has(tabId)) return;
    tabActions.current.add(tabId);
    setPendingTabIds(new Set(tabActions.current));
    try {
      await action();
    } finally {
      tabActions.current.delete(tabId);
      setPendingTabIds(new Set(tabActions.current));
    }
  };

  const openNewLocalTab = () => {
    const newTab = createLocalTab(t("localPowershell"));
    setTabs((prev) => [...prev, newTab]);
    setActiveTabId(newTab.tabId);
  };

  const openNewSshTab = (draft: SshConnectionDraft, profileId?: string) => {
    setSshModalOpen(false);
    const id = `tab-${nextTabCounter++}`;
    const newTab: TabDescriptor = {
      tabId: id,
      title: `${draft.username}@${draft.host}:${draft.port}`,
      environment: draft.environment,
      target: { kind: "ssh", config: draft },
      backendSessionId: null,
      hexMode: false,
      status: "connecting",
      errorMessage: null,
      pendingHostKey: null,
      cols: draft.cols ?? 120,
      rows: draft.rows ?? 32,
      profileId,
    };
    setTabs((prev) => [...prev, newTab]);
    setActiveTabId(id);
    if (profileId) void touchProfile(profileId);
  };

  const openNewSerialTab = (draft: SerialConnectionDraft, profileId?: string) => {
    setSerialModalOpen(false);
    const id = `tab-${nextTabCounter++}`;
    const newTab: TabDescriptor = {
      tabId: id,
      title: `${draft.portName}@${draft.baudRate}`,
      environment: draft.environment,
      target: { kind: "serial", config: draft },
      backendSessionId: null,
      hexMode: false,
      status: "connecting",
      errorMessage: null,
      pendingHostKey: null,
      cols: 120,
      rows: 32,
      profileId,
    };
    setTabs((prev) => [...prev, newTab]);
    setActiveTabId(id);
    if (profileId) void touchProfile(profileId);
  };

  const trustHostKeyAndReconnect = (tab: TabDescriptor) => runTabAction(tab.tabId, async () => {
    if (tab.target.kind !== "ssh" || !tab.pendingHostKey) return;
    if (!(await closeExistingSession(tab))) return;
    sessionClosers.current.delete(tab.tabId);
    const trustedConfig: SshConnectionDraft = {
      ...tab.target.config,
      trustFingerprintSha256: tab.pendingHostKey.fingerprintSha256,
    };
    setTabs((prev) =>
      prev.map((item) =>
        item.tabId === tab.tabId
          ? {
              ...item,
              target: { kind: "ssh", config: trustedConfig },
              backendSessionId: null,
              status: "connecting",
              pendingHostKey: null,
              errorMessage: null,
            }
          : item
      )
    );
  });

  const reconnectTab = (tab: TabDescriptor) => runTabAction(tab.tabId, async () => {
    if (!(await closeExistingSession(tab))) return;
    sessionClosers.current.delete(tab.tabId);
    if (tab.profileId) void touchProfile(tab.profileId);
    const freshTarget =
      tab.target.kind === "local"
        ? ({ kind: "local" } as const)
        : tab.target.kind === "serial"
          ? ({ kind: "serial", config: { ...tab.target.config } } as const)
          : ({ kind: "ssh", config: { ...tab.target.config } } as const);
    setTabs((prev) =>
      prev.map((item) =>
        item.tabId === tab.tabId
          ? {
              ...item,
              target: freshTarget,
              backendSessionId: null,
              status: "connecting",
              errorMessage: null,
              pendingHostKey: null,
            }
          : item
      )
    );
  });

  const closeTab = (tabId: string) => runTabAction(tabId, async () => {
    const targetTab = tabs.find((item) => item.tabId === tabId);
    if (dirtySftpTabs.current.has(tabId) && !window.confirm(t("sftpDiscardTab"))) return;
    if (!targetTab || !(await closeExistingSession(targetTab))) return;
    sessionClosers.current.delete(tabId);
    setTabs((prev) => {
      const remaining = prev.filter((item) => item.tabId !== tabId);
      if (activeTabId === tabId) {
        setActiveTabId(remaining[remaining.length - 1]?.tabId ?? "");
      }
      return remaining;
    });
  });

  const envBadgeLabel = (env: EnvironmentTag, targetKind?: SessionTargetKind) => {
    const prefix =
      targetKind === "ssh"
        ? " / SSH"
        : targetKind === "serial"
          ? " / SERIAL"
          : "";
    switch (env) {
      case "production":
        return `${t("envProduction")}${prefix}`;
      case "staging":
        return `${t("envStaging")}${prefix}`;
      case "development":
        return `${t("envDevelopment")}${prefix}`;
      default:
        return t("envLocal");
    }
  };

  type SessionTargetKind = TabDescriptor["target"]["kind"];

  const toggleLanguage = () => {
    const next = i18n.language.startsWith("ja") ? "en" : "ja";
    void i18n.changeLanguage(next);
  };

  return (
    <div className="app-shell">
      <header className="topbar">
        <div className="topbar-left">
          <span className="brand-title">{t("brand")}</span>
          {activeTab && (
            <span
              className="env-badge"
              data-env={activeTab.environment}
              aria-label={envBadgeLabel(activeTab.environment, activeTab.target.kind)}
            >
              <span>{activeTab.environment === "production" ? "▲" : "●"}</span>
              <span>{envBadgeLabel(activeTab.environment, activeTab.target.kind)}</span>
            </span>
          )}
        </div>
        <div className="topbar-right">
          <button type="button" className="btn btn-secondary" onClick={toggleLanguage}>
            {t("langToggle")}
          </button>
          <button
            type="button"
            className="btn btn-secondary"
            onClick={() =>
              setTheme((prev) => (prev === "dark" ? "high-contrast-dark" : "dark"))
            }
          >
            {theme === "dark" ? t("highContrastOff") : t("highContrastOn")}
          </button>
          <button type="button" className="btn btn-secondary" onClick={() => setLogDrawerOpen(true)}>
            {t("searchLogs")}
          </button>
          <button
            type="button"
            className="btn btn-secondary"
            onClick={() => {
              void invoke<{ bundleDir: string; eventCount: number }>("export_support_bundle")
                .then((res) => setBundleNotice(res.bundleDir))
                .catch((err: unknown) => setBundleNotice(String(err)));
            }}
          >
            {t("exportBundle")}
          </button>
          <button type="button" className="btn btn-secondary" onClick={openNewLocalTab}>
            {t("newLocalTab")}
          </button>
          <button type="button" className="btn btn-secondary" onClick={() => setSerialModalOpen(true)}>
            {t("newSerialConnection")}
          </button>
          <button
            type="button"
            className="btn btn-primary"
            onClick={() => setSshModalOpen(true)}
          >
            {t("newSshConnection")}
          </button>
        </div>
      </header>

      <div className="workspace" style={{ gridTemplateColumns: `${visibleSidebarWidth}px var(--iris-space-2) minmax(0, 1fr)` }}>
        <aside id="session-sidebar" className="sidebar" aria-label={t("sidebarAria")}>
          <span className="sidebar-section-label">{t("sidebarHeading")}</span>
          {sidebarError && <div className="state-card state-card-error" role="alert">
            <span>{t("sidebarWidthError", { error: sidebarError })}</span>
            <button type="button" className="btn btn-secondary" onClick={() => updateSidebarWidth(sidebarWidthRef.current, true)}>{t("sidebarWidthRetry")}</button>
          </div>}
          <input
            type="search"
            className="search-input"
            placeholder={t("filterPlaceholder")}
            value={filterText}
            onChange={(e) => setFilterText(e.target.value)}
          />
          {profileUseError && (
            <div className="state-card state-card-error" role="alert">
              <span>{t("profileTouchFailed", { error: profileUseError.error })}</span>
              <button type="button" className="btn btn-secondary" disabled={touchingProfileIds.has(profileUseError.id)} onClick={() => void touchProfile(profileUseError.id)}>
                {t("profileRetryTouch")}
              </button>
              <button type="button" className="btn btn-secondary" onClick={() => setProfileUseError(null)}>
                {t("close")}
              </button>
            </div>
          )}

          {tabs.length === 0 ? (
            <div className="state-card">
              <span>{t("stateInitial")}</span>
              <button type="button" className="btn btn-secondary" onClick={openNewLocalTab}>
                {t("newLocalTab")}
              </button>
            </div>
          ) : visibleTabs.length === 0 ? (
            <div className="state-card">
              <span>{t("stateEmpty", { query: filterText })}</span>
              <button
                type="button"
                className="btn btn-secondary"
                onClick={() => setFilterText("")}
              >
                {t("clearFilter")}
              </button>
            </div>
          ) : (
            <div className="session-list">
              {visibleTabs.map((tab) => (
                <button
                  key={tab.tabId}
                  type="button"
                  className="session-item"
                  data-active={tab.tabId === activeTab?.tabId}
                  onClick={() => setActiveTabId(tab.tabId)}
                >
                  <span>{tab.title}</span>
                  <span className="tabular-nums">
                    {tab.backendSessionId ?? tab.status}
                  </span>
                </button>
              ))}
            </div>
          )}
          {tabs.map((tab) =>
            tab.target.kind === "ssh"
              ? <SftpSidebar key={tab.tabId} tabId={tab.tabId} sessionId={tab.backendSessionId}
                  hidden={tab.tabId !== activeTab?.tabId} onDirtyChange={handleSftpDirtyChange} />
              : null
          )}
        </aside>

        <div className="sidebar-resizer" role="separator" aria-label={t("sidebarResize")}
          aria-orientation="vertical" aria-controls="session-sidebar" tabIndex={0}
          aria-valuemin={SIDEBAR_MIN} aria-valuemax={SIDEBAR_MAX} aria-valuenow={visibleSidebarWidth}
          onPointerDown={(event) => {
            if (event.button !== 0) return;
            sidebarDrag.current = { x: event.clientX, width: visibleSidebarWidth };
            event.currentTarget.setPointerCapture(event.pointerId);
          }}
          onPointerMove={(event) => {
            if (sidebarDrag.current) updateSidebarWidth(sidebarDrag.current.width + event.clientX - sidebarDrag.current.x, false);
          }}
          onPointerUp={() => {
            if (sidebarDrag.current) {
              sidebarDrag.current = null;
              updateSidebarWidth(sidebarWidthRef.current, true);
            }
          }}
          onPointerCancel={() => {
            if (sidebarDrag.current) {
              sidebarDrag.current = null;
              updateSidebarWidth(sidebarWidthRef.current, true);
            }
          }}
          onLostPointerCapture={() => {
            if (sidebarDrag.current) {
              sidebarDrag.current = null;
              updateSidebarWidth(sidebarWidthRef.current, true);
            }
          }}
          onDoubleClick={() => updateSidebarWidth(SIDEBAR_DEFAULT, true)}
          onKeyDown={(event) => {
            const step = event.shiftKey ? 40 : 10;
            const next = event.key === "ArrowLeft" ? visibleSidebarWidth - step
              : event.key === "ArrowRight" ? visibleSidebarWidth + step
              : event.key === "Home" ? SIDEBAR_MIN
              : event.key === "End" ? SIDEBAR_MAX : null;
            if (next !== null) { event.preventDefault(); updateSidebarWidth(next, true); }
          }} />

        <div className="main-column">
          <div className="tabbar" role="tablist">
            {tabs.map((tab) => (
              <div
                key={tab.tabId}
                role="tab"
                tabIndex={0}
                aria-selected={tab.tabId === activeTab?.tabId}
                className="tab-chip"
                data-active={tab.tabId === activeTab?.tabId}
                data-env={tab.environment}
                onClick={() => setActiveTabId(tab.tabId)}
                onKeyDown={(e) => {
                  if (e.key === "Enter" || e.key === " ") {
                    setActiveTabId(tab.tabId);
                  }
                }}
              >
                <span>{tab.environment === "production" ? "▲" : "●"}</span>
                <span>{tab.title}</span>
                <button
                  type="button"
                  className="tab-close-btn"
                  aria-label={t("closeTab")}
                  disabled={pendingTabIds.has(tab.tabId)}
                  onClick={(e) => {
                    e.stopPropagation();
                    void closeTab(tab.tabId);
                  }}
                >
                  ×
                </button>
              </div>
            ))}
          </div>

          <main className="terminal-stage">
            {activeTab?.target.kind === "serial" && <div className="terminal-context-actions">
              <button type="button" className="btn btn-secondary"
                aria-pressed={activeTab.hexMode}
                disabled={activeTab.status !== "ready" || !activeTab.backendSessionId || pendingTabIds.has(activeTab.tabId)}
                onClick={() => {
                  const sessionId = activeTab.backendSessionId;
                  if (sessionId) {
                    setTabs((previous) => toggleSerialHexMode(previous, activeTab.tabId, sessionId));
                  }
                }}>
                {activeTab.hexMode ? t("hexModeOn") : t("hexModeOff")}
              </button>
            </div>}
            {activeTab?.target.kind === "ssh" && <div className="terminal-context-actions">
              <button type="button" className="btn btn-secondary"
                disabled={activeTab.status !== "ready" || !activeTab.backendSessionId || pendingTabIds.has(activeTab.tabId)}
                onClick={() => setForwardSessionId(activeTab.backendSessionId)}>
                {t("forwardTitle")}
              </button>
            </div>}
            {tabs.map((tab) => {
              const isCurrent = tab.tabId === activeTab?.tabId;
              return (
                <div
                  key={tab.tabId}
                  className="terminal-pane-wrapper"
                  data-hidden={!isCurrent}
                  aria-busy={pendingTabIds.has(tab.tabId)}
                >
                  {tab.pendingHostKey ? (
                    <div className="state-card state-card-warning overlay-panel" role="alert">
                      <strong>{t("tofuTitle")}</strong>
                      <span>
                        {t("tofuDescription", {
                          hostPort: tab.pendingHostKey.hostPort,
                        })}
                      </span>
                      <div className="code-fingerprint">
                        <div>
                          {t("tofuAlgorithm")}: {tab.pendingHostKey.algorithm}
                        </div>
                        <div>
                          {t("tofuFingerprint")}: {tab.pendingHostKey.fingerprintSha256}
                        </div>
                      </div>
                      <div className="modal-actions">
                        <button
                          type="button"
                          className="btn btn-secondary"
                          disabled={pendingTabIds.has(tab.tabId)}
                          onClick={() => void closeTab(tab.tabId)}
                        >
                          {t("cancel")}
                        </button>
                        <button
                          type="button"
                          className="btn btn-primary"
                          disabled={pendingTabIds.has(tab.tabId)}
                          onClick={() => void trustHostKeyAndReconnect(tab)}
                        >
                          {t("tofuTrustAction")}
                        </button>
                      </div>
                    </div>
                  ) : tab.status === "error" ? (
                    <div className="state-card state-card-error overlay-panel" role="alert">
                      <strong>{t("errorTitle")}</strong>
                      <span>{tab.errorMessage ?? t("errorFallback")}</span>
                      <div className="modal-actions">
                        <button
                          type="button"
                          className="btn btn-secondary"
                          disabled={pendingTabIds.has(tab.tabId)}
                          onClick={() => void closeTab(tab.tabId)}
                        >
                          {t("closeTab")}
                        </button>
                        <button
                          type="button"
                          className="btn btn-primary"
                          disabled={pendingTabIds.has(tab.tabId)}
                          onClick={() => void reconnectTab(tab)}
                        >
                          {t("retryConnection")}
                        </button>
                      </div>
                    </div>
                  ) : tab.status === "closed" ? (
                    <div className="state-card overlay-panel">
                      <span>{t("errorFallback")}</span>
                      <div className="modal-actions">
                        <button
                          type="button"
                          className="btn btn-secondary"
                          disabled={pendingTabIds.has(tab.tabId)}
                          onClick={() => void closeTab(tab.tabId)}
                        >
                          {t("closeTab")}
                        </button>
                        <button
                          type="button"
                          className="btn btn-primary"
                          disabled={pendingTabIds.has(tab.tabId)}
                          onClick={() => void reconnectTab(tab)}
                        >
                          {t("retryConnection")}
                        </button>
                      </div>
                    </div>
                  ) : (
                    <TerminalPane
                      tabId={tab.tabId}
                      isActive={isCurrent}
                      hexMode={tab.target.kind === "serial" && tab.hexMode}
                      target={tab.target}
                      theme={theme}
                      onSessionStarting={handleSessionStarting}
                      onSessionReady={handleSessionReady}
                      onHostKeyRequired={handleHostKeyRequired}
                      onDimensionsChange={handleDimensionsChange}
                      onSessionClosed={handleSessionClosed}
                      onSessionError={handleSessionError}
                    />
                  )}
                </div>
              );
            })}
          </main>
        </div>
      </div>

      {logDrawerOpen && (
        <LogSearchDrawer
          currentSessionId={activeTab?.backendSessionId ?? null}
          onClose={() => setLogDrawerOpen(false)}
        />
      )}
      {forwardTab?.backendSessionId && <PortForwardDrawer
        key={forwardTab.backendSessionId}
        sessionId={forwardTab.backendSessionId}
        destination={forwardTab.title}
        onClose={() => setForwardSessionId(null)}
      />}

      {serialModalOpen && (
        <SerialConnectModal
          onSubmit={openNewSerialTab}
          onCancel={() => setSerialModalOpen(false)}
        />
      )}

      {sshModalOpen && (
        <SshConnectModal
          onSubmit={openNewSshTab}
          onCancel={() => setSshModalOpen(false)}
        />
      )}

      {bundleNotice && (
        <div className="state-card" role="status">
          <span>{bundleNotice}</span>
          <div className="modal-actions">
            <button
              type="button"
              className="btn btn-primary"
              onClick={() => {
                void invoke("open_support_bundle_dir", { bundleDir: bundleNotice }).catch(
                  (err: unknown) => setBundleNotice(String(err))
                );
              }}
            >
              {t("openInExplorer")}
            </button>
            <button type="button" className="btn btn-secondary" onClick={() => setBundleNotice(null)}>
              {t("close")}
            </button>
          </div>
        </div>
      )}
      <footer className="statusbar tabular-nums">
        <span>
          {runtime
            ? t("modeFormat", {
                mode: runtime.portableMode ? t("modePortable") : t("modeStandard"),
                dir: runtime.dataDir,
              })
            : t("modeDetecting")}
        </span>
        <span>
          {t("statusMetrics", {
            count: tabs.length,
            cols: activeTab?.cols ?? 120,
            rows: activeTab?.rows ?? 32,
            version: runtime?.version ?? "0.1.0",
          })}
        </span>
      </footer>
    </div>
  );
}

