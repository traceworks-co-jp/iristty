import { useCallback, useEffect, useMemo, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { useTranslation } from "react-i18next";
import { LogSearchDrawer } from "./components/LogSearchDrawer";
import { SshConnectModal } from "./components/SshConnectModal";
import { TerminalPane } from "./components/TerminalPane";
import type {
  EnvironmentTag,
  PendingHostKeyPrompt,
  SshConnectionDraft,
  TabDescriptor,
} from "./types/session";

interface RuntimeInfo {
  version: string;
  portableMode: boolean;
  dataDir: string;
}

let nextTabCounter = 1;

function createLocalTab(label: string): TabDescriptor {
  const id = `tab-${nextTabCounter++}`;
  return {
    tabId: id,
    title: label,
    environment: "local",
    target: { kind: "local" },
    backendSessionId: null,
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
  const [logDrawerOpen, setLogDrawerOpen] = useState(false);
  const [runtime, setRuntime] = useState<RuntimeInfo | null>(null);
  const [theme, setTheme] = useState<"dark" | "high-contrast-dark">("dark");

  useEffect(() => {
    void invoke<RuntimeInfo>("get_runtime_info").then(setRuntime);
  }, []);

  const activeTab = useMemo(
    () => tabs.find((tab) => tab.tabId === activeTabId) ?? tabs[0] ?? null,
    [activeTabId, tabs]
  );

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

  const openNewLocalTab = () => {
    const newTab = createLocalTab(t("localPowershell"));
    setTabs((prev) => [...prev, newTab]);
    setActiveTabId(newTab.tabId);
  };

  const openNewSshTab = (draft: SshConnectionDraft) => {
    setSshModalOpen(false);
    const id = `tab-${nextTabCounter++}`;
    const newTab: TabDescriptor = {
      tabId: id,
      title: `${draft.username}@${draft.host}:${draft.port}`,
      environment: draft.environment,
      target: { kind: "ssh", config: draft },
      backendSessionId: null,
      status: "connecting",
      errorMessage: null,
      pendingHostKey: null,
      cols: 120,
      rows: 32,
    };
    setTabs((prev) => [...prev, newTab]);
    setActiveTabId(id);
  };

  const trustHostKeyAndReconnect = (tab: TabDescriptor) => {
    if (tab.target.kind !== "ssh" || !tab.pendingHostKey) return;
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
              status: "connecting",
              pendingHostKey: null,
              errorMessage: null,
            }
          : item
      )
    );
  };

  const reconnectTab = (tab: TabDescriptor) => {
    const freshTarget =
      tab.target.kind === "local"
        ? ({ kind: "local" } as const)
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
  };

  const closeTab = (tabId: string) => {
    setTabs((prev) => {
      const remaining = prev.filter((item) => item.tabId !== tabId);
      if (activeTabId === tabId) {
        setActiveTabId(remaining[remaining.length - 1]?.tabId ?? "");
      }
      return remaining;
    });
  };

  const envBadgeLabel = (env: EnvironmentTag) => {
    switch (env) {
      case "production":
        return t("envProduction");
      case "staging":
        return t("envStaging");
      case "development":
        return t("envDevelopment");
      default:
        return t("envLocal");
    }
  };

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
              aria-label={envBadgeLabel(activeTab.environment)}
            >
              <span>{activeTab.environment === "production" ? "▲" : "●"}</span>
              <span>{envBadgeLabel(activeTab.environment)}</span>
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
          <button type="button" className="btn btn-secondary" onClick={openNewLocalTab}>
            {t("newLocalTab")}
          </button>
          {/* IRIS-UI-004: Single primary action in top region */}
          <button
            type="button"
            className="btn btn-primary"
            onClick={() => setSshModalOpen(true)}
          >
            {t("newSshConnection")}
          </button>
        </div>
      </header>

      <div className="workspace">
        <aside className="sidebar" aria-label={t("sidebarAria")}>
          <span className="sidebar-section-label">{t("sidebarHeading")}</span>
          <input
            type="search"
            className="search-input"
            placeholder={t("filterPlaceholder")}
            value={filterText}
            onChange={(e) => setFilterText(e.target.value)}
          />

          {tabs.length === 0 ? (
            <div className="state-card">
              <span>{t("stateInitial")}</span>
              <button type="button" className="btn btn-secondary" onClick={() => setLogDrawerOpen(true)}>
            {t("searchLogs")}
          </button>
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
        </aside>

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
                  onClick={(e) => {
                    e.stopPropagation();
                    closeTab(tab.tabId);
                  }}
                >
                  ×
                </button>
              </div>
            ))}
          </div>

          <main className="terminal-stage">
            {tabs.map((tab) => {
              const isCurrent = tab.tabId === activeTab?.tabId;
              return (
                <div
                  key={tab.tabId}
                  className="terminal-pane-wrapper"
                  data-hidden={!isCurrent}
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
                          onClick={() => closeTab(tab.tabId)}
                        >
                          {t("cancel")}
                        </button>
                        <button
                          type="button"
                          className="btn btn-primary"
                          onClick={() => trustHostKeyAndReconnect(tab)}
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
                          onClick={() => closeTab(tab.tabId)}
                        >
                          {t("closeTab")}
                        </button>
                        <button
                          type="button"
                          className="btn btn-primary"
                          onClick={() => reconnectTab(tab)}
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
                          onClick={() => closeTab(tab.tabId)}
                        >
                          {t("closeTab")}
                        </button>
                        <button
                          type="button"
                          className="btn btn-primary"
                          onClick={() => reconnectTab(tab)}
                        >
                          {t("retryConnection")}
                        </button>
                      </div>
                    </div>
                  ) : (
                    <TerminalPane
                      tabId={tab.tabId}
                      isActive={isCurrent}
                      target={tab.target}
                      theme={theme}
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

      {sshModalOpen && (
        <SshConnectModal
          onSubmit={openNewSshTab}
          onCancel={() => setSshModalOpen(false)}
        />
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

