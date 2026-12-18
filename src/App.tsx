import { useCallback, useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { TerminalPane } from "./components/TerminalPane";

type ViewState = "initial" | "editing" | "loading" | "empty" | "error" | "ready";

interface RuntimeInfo {
  version: string;
  portableMode: boolean;
  dataDir: string;
}

export function App() {
  const [viewState, setViewState] = useState<ViewState>("loading");
  const [filterText, setFilterText] = useState("");
  const [sessionId, setSessionId] = useState<string | null>(null);
  const [dims, setDims] = useState({ cols: 120, rows: 32 });
  const [errorMessage, setErrorMessage] = useState<string | null>(null);
  const [runtime, setRuntime] = useState<RuntimeInfo | null>(null);
  const [theme, setTheme] = useState<"dark" | "high-contrast-dark">("dark");
  const [reloadNonce, setReloadNonce] = useState(0);

  useEffect(() => {
    document.documentElement.setAttribute("data-theme", theme);
  }, [theme]);

  useEffect(() => {
    void invoke<RuntimeInfo>("get_runtime_info").then(setRuntime);
  }, []);

  const handleSessionReady = useCallback((id: string, cols: number, rows: number) => {
    setSessionId(id);
    setDims({ cols, rows });
    setErrorMessage(null);
    setViewState("ready");
  }, []);

  const handleSessionError = useCallback((message: string) => {
    setErrorMessage(message);
    setViewState("error");
  }, []);

  const handleFilterChange = (value: string) => {
    setFilterText(value);
    if (!sessionId) return;
    const matches = "local powershell".includes(value.trim().toLowerCase());
    setViewState(value.trim().length > 0 ? (matches ? "editing" : "empty") : "ready");
  };

  const handleReconnect = () => {
    setViewState("loading");
    setErrorMessage(null);
    setReloadNonce((n) => n + 1);
  };

  return (
    <div className="app-shell">
      <header className="topbar">
        <div className="topbar-left">
          <span className="brand-title">IrisTTY</span>
          <span className="env-badge" aria-label="Environment Local">
            <span>●</span>
            <span>LOCAL / PTY</span>
          </span>
        </div>
        <div className="topbar-right">
          <button
            type="button"
            className="btn btn-secondary"
            onClick={() =>
              setTheme((t) => (t === "dark" ? "high-contrast-dark" : "dark"))
            }
          >
            {theme === "dark" ? "High Contrast: OFF" : "High Contrast: ON"}
          </button>
          {/* IRIS-UI-004: Single primary action in top region */}
          <button
            type="button"
            className="btn btn-primary"
            disabled={viewState === "loading"}
            onClick={handleReconnect}
          >
            {viewState === "loading" ? "Starting Shell..." : "Restart Local Shell"}
          </button>
        </div>
      </header>

      <div className="workspace">
        <aside className="sidebar" aria-label="Session Inventory">
          <span className="sidebar-section-label">Active & Saved Hosts</span>
          <input
            type="search"
            className="search-input"
            placeholder="Filter hosts (Ctrl+K)..."
            value={filterText}
            onChange={(e) => handleFilterChange(e.target.value)}
          />

          {viewState === "initial" && (
            <div className="state-card">
              <span>No active connection yet.</span>
              <button type="button" className="btn btn-secondary" onClick={handleReconnect}>
                Open Local Shell
              </button>
            </div>
          )}

          {viewState === "loading" && (
            <div className="state-card">
              <span>Initializing ConPTY stream...</span>
            </div>
          )}

          {viewState === "empty" && (
            <div className="state-card">
              <span>No hosts match &ldquo;{filterText}&rdquo;.</span>
              <button
                type="button"
                className="btn btn-secondary"
                onClick={() => handleFilterChange("")}
              >
                Clear Filter
              </button>
            </div>
          )}

          {viewState === "error" && (
            <div className="state-card state-card-error" role="alert">
              <strong>Session Error</strong>
              <span>{errorMessage ?? "Unexpected PTY failure."}</span>
              <button type="button" className="btn btn-secondary" onClick={handleReconnect}>
                Retry Connection
              </button>
            </div>
          )}

          {(viewState === "ready" || viewState === "editing") && sessionId && (
            <div className="session-list">
              <button type="button" className="session-item" data-active="true">
                <span>Local PowerShell</span>
                <span className="tabular-nums">{sessionId}</span>
              </button>
            </div>
          )}
        </aside>

        <main className="terminal-stage">
          <TerminalPane
            key={reloadNonce}
            onSessionReady={handleSessionReady}
            onSessionError={handleSessionError}
          />
        </main>
      </div>

      <footer className="statusbar tabular-nums">
        <span>
          {runtime
            ? `Mode: ${runtime.portableMode ? "PORTABLE" : "STANDARD"} (${runtime.dataDir})`
            : "Mode: Detecting..."}
        </span>
        <span>
          TTY {dims.cols}x{dims.rows} | v{runtime?.version ?? "0.1.0"}
        </span>
      </footer>
    </div>
  );
}
