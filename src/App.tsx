import { useCallback, useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { useTranslation } from "react-i18next";
import { TerminalPane } from "./components/TerminalPane";

type ViewState = "initial" | "editing" | "loading" | "empty" | "error" | "ready";

interface RuntimeInfo {
  version: string;
  portableMode: boolean;
  dataDir: string;
}

export function App() {
  const { t, i18n } = useTranslation();
  const [viewState, setViewState] = useState<ViewState>("loading");
  const [filterText, setFilterText] = useState("");
  const [sessionId, setSessionId] = useState<string | null>(null);
  const [shellMounted, setShellMounted] = useState(true);
  const [confirmingRestart, setConfirmingRestart] = useState(false);
  const [dims, setDims] = useState({ cols: 120, rows: 32 });
  const [errorMessage, setErrorMessage] = useState<string | null>(null);
  const [runtime, setRuntime] = useState<RuntimeInfo | null>(null);
  const [theme, setTheme] = useState<"dark" | "high-contrast-dark">("dark");
  const [reloadNonce, setReloadNonce] = useState(0);

  useEffect(() => {
    void invoke<RuntimeInfo>("get_runtime_info").then(setRuntime);
  }, []);

  const matchesHostFilter = useCallback(
    (query: string) => {
      const normalized = query.trim().toLowerCase();
      if (!normalized) return true;
      const label = t("localPowershell").toLowerCase();
      return "local powershell".includes(normalized) || label.includes(normalized);
    },
    [t]
  );

  const handleSessionReady = useCallback(
    (id: string, cols: number, rows: number) => {
      setSessionId(id);
      setDims({ cols, rows });
      setErrorMessage(null);
      setFilterText((currentFilter) => {
        if (currentFilter.trim().length > 0) {
          setViewState(matchesHostFilter(currentFilter) ? "editing" : "empty");
        } else {
          setViewState("ready");
        }
        return currentFilter;
      });
    },
    [matchesHostFilter]
  );

  const handleDimensionsChange = useCallback((cols: number, rows: number) => {
    setDims({ cols, rows });
  }, []);

  const handleSessionClosed = useCallback((reason?: string | null) => {
    setSessionId(null);
    setShellMounted(false);
    setConfirmingRestart(false);
    if (reason) {
      setErrorMessage(reason);
      setViewState("error");
    } else {
      setErrorMessage(null);
      setViewState("initial");
    }
  }, []);

  const handleSessionError = useCallback((message: string) => {
    setErrorMessage(message);
    setViewState("error");
  }, []);

  const handleFilterChange = (value: string) => {
    setFilterText(value);
    if (!sessionId) return;
    if (value.trim().length === 0) {
      setViewState("ready");
    } else {
      setViewState(matchesHostFilter(value) ? "editing" : "empty");
    }
  };

  const startOrRestartShell = () => {
    setConfirmingRestart(false);
    setSessionId(null);
    setErrorMessage(null);
    setViewState("loading");
    setShellMounted(true);
    setReloadNonce((n) => n + 1);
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
          <span className="env-badge" aria-label={t("envLocal")}>
            <span>●</span>
            <span>{t("envLocal")}</span>
          </span>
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

          {/* シェル未起動時は単一 Primary アクション、稼働中の再起動は破壊的操作として分離・確認ステップ必須化 */}
          {!sessionId ? (
            <button
              type="button"
              className="btn btn-primary"
              disabled={viewState === "loading"}
              onClick={startOrRestartShell}
            >
              {viewState === "loading" ? t("startingShell") : t("openLocalShell")}
            </button>
          ) : confirmingRestart ? (
            <div className="confirm-group" role="group" aria-label={t("confirmRestartPrompt")}>
              <span className="confirm-label">{t("confirmRestartPrompt")}</span>
              <button
                type="button"
                className="btn btn-secondary"
                onClick={() => setConfirmingRestart(false)}
              >
                {t("cancel")}
              </button>
              <button type="button" className="btn btn-danger" onClick={startOrRestartShell}>
                {t("confirmRestartAction")}
              </button>
            </div>
          ) : (
            <button
              type="button"
              className="btn btn-danger-outline"
              onClick={() => setConfirmingRestart(true)}
            >
              {t("restartShell")}
            </button>
          )}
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
            onChange={(e) => handleFilterChange(e.target.value)}
          />

          {viewState === "initial" && (
            <div className="state-card">
              <span>{t("stateInitial")}</span>
              <button type="button" className="btn btn-primary" onClick={startOrRestartShell}>
                {t("openLocalShell")}
              </button>
            </div>
          )}

          {viewState === "loading" && (
            <div className="state-card">
              <span>{t("stateLoading")}</span>
            </div>
          )}

          {viewState === "empty" && (
            <div className="state-card">
              <span>{t("stateEmpty", { query: filterText })}</span>
              <button
                type="button"
                className="btn btn-secondary"
                onClick={() => handleFilterChange("")}
              >
                {t("clearFilter")}
              </button>
            </div>
          )}

          {viewState === "error" && (
            <div className="state-card state-card-error" role="alert">
              <strong>{t("errorTitle")}</strong>
              <span>{errorMessage ?? t("errorFallback")}</span>
              <button type="button" className="btn btn-secondary" onClick={startOrRestartShell}>
                {t("retryConnection")}
              </button>
            </div>
          )}

          {(viewState === "ready" || viewState === "editing") && sessionId && (
            <div className="session-list">
              <button type="button" className="session-item" data-active="true">
                <span>{t("localPowershell")}</span>
                <span className="tabular-nums">{sessionId}</span>
              </button>
            </div>
          )}
        </aside>

        <main className="terminal-stage">
          {shellMounted && (
            <TerminalPane
              key={reloadNonce}
              theme={theme}
              onSessionReady={handleSessionReady}
              onDimensionsChange={handleDimensionsChange}
              onSessionClosed={handleSessionClosed}
              onSessionError={handleSessionError}
            />
          )}
        </main>
      </div>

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
            cols: dims.cols,
            rows: dims.rows,
            version: runtime?.version ?? "0.1.0",
          })}
        </span>
      </footer>
    </div>
  );
}
