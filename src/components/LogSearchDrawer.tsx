import { FormEvent, useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { useTranslation } from "react-i18next";

type ViewState = "initial" | "editing" | "loading" | "empty" | "error" | "ready";

interface LoggedSessionSummary {
  sessionId: string;
  hostLabel: string;
  environment: string;
  startedAtMs: number;
  lineCount: number;
}

interface LogSearchHit {
  lineId: number;
  sessionId: string;
  hostLabel: string;
  environment: string;
  timestampMs: number;
  cleanLine: string;
}

interface LogSearchDrawerProps {
  currentSessionId: string | null;
  onClose: () => void;
}

export function LogSearchDrawer({ currentSessionId, onClose }: LogSearchDrawerProps) {
  const { t } = useTranslation();
  const [query, setQuery] = useState("");
  const [scopeCurrent, setScopeCurrent] = useState(false);
  const [viewState, setViewState] = useState<ViewState>("initial");
  const [sessions, setSessions] = useState<LoggedSessionSummary[]>([]);
  const [hits, setHits] = useState<LogSearchHit[]>([]);
  const [errorMessage, setErrorMessage] = useState<string | null>(null);

  useEffect(() => {
    void invoke<LoggedSessionSummary[]>("list_logged_sessions", { limit: 20 })
      .then(setSessions)
      .catch(() => {});
  }, []);

  const runSearch = async (searchText: string, scoped: boolean) => {
    const trimmed = searchText.trim();
    if (!trimmed) {
      setHits([]);
      setViewState("initial");
      return;
    }

    setViewState("loading");
    setErrorMessage(null);
    try {
      const results = await invoke<LogSearchHit[]>("search_session_logs", {
        query: trimmed,
        sessionId: scoped && currentSessionId ? currentSessionId : null,
        limit: 100,
      });
      setHits(results);
      setViewState(results.length === 0 ? "empty" : "ready");
    } catch (err: unknown) {
      setErrorMessage(String(err));
      setViewState("error");
    }
  };

  const handleSubmit = (e: FormEvent) => {
    e.preventDefault();
    void runSearch(query, scopeCurrent);
  };

  return (
    <div className="modal-backdrop" role="dialog" aria-modal="true" aria-label={t("logDrawerTitle")}>
      <div className="modal-dialog log-drawer-dialog">
        <div className="topbar">
          <h2 className="modal-title">{t("logDrawerTitle")}</h2>
          <button type="button" className="btn btn-secondary" onClick={onClose}>
            {t("close")}
          </button>
        </div>

        <form className="form-grid" onSubmit={handleSubmit}>
          <div className="log-search-row">
            <input
              type="search"
              className="field-input"
              placeholder={t("logSearchPlaceholder")}
              value={query}
              onChange={(e) => {
                setQuery(e.target.value);
                if (viewState === "ready" || viewState === "empty") {
                  setViewState("editing");
                }
              }}
              autoFocus
            />
            <button type="submit" className="btn btn-primary" disabled={viewState === "loading"}>
              {t("logSearchAction")}
            </button>
          </div>

          <div className="log-scope-row">
            <button
              type="button"
              className="btn btn-secondary"
              aria-pressed={!scopeCurrent}
              onClick={() => {
                setScopeCurrent(false);
                if (query.trim()) void runSearch(query, false);
              }}
            >
              {t("logScopeAll")}
            </button>
            {currentSessionId && (
              <button
                type="button"
                className="btn btn-secondary"
                aria-pressed={scopeCurrent}
                onClick={() => {
                  setScopeCurrent(true);
                  if (query.trim()) void runSearch(query, true);
                }}
              >
                {t("logScopeCurrent", { id: currentSessionId })}
              </button>
            )}
          </div>
        </form>

        <div className="log-drawer-body">
          <section className="log-sessions-col">
            <span className="sidebar-section-label">{t("logSessionsHeading")}</span>
            <div className="session-list">
              {sessions.map((s) => (
                <div key={s.sessionId} className="state-card">
                  <strong>{s.hostLabel}</strong>
                  <span className="tabular-nums">
                    {s.sessionId} · {t("logLinesCount", { count: s.lineCount })}
                  </span>
                </div>
              ))}
            </div>
          </section>

          <section className="log-hits-col">
            {viewState === "initial" && (
              <div className="state-card">
                <span>{t("logInitial")}</span>
              </div>
            )}
            {viewState === "loading" && (
              <div className="state-card">
                <span>{t("logLoading")}</span>
              </div>
            )}
            {viewState === "empty" && (
              <div className="state-card">
                <span>{t("logEmpty", { query })}</span>
              </div>
            )}
            {viewState === "error" && (
              <div className="state-card state-card-error" role="alert">
                <strong>{t("errorTitle")}</strong>
                <span>{errorMessage}</span>
              </div>
            )}
            {(viewState === "ready" || viewState === "editing") && hits.length > 0 && (
              <div className="log-hits-list">
                {hits.map((hit) => (
                  <div key={hit.lineId} className="log-hit-row">
                    <div className="log-hit-meta tabular-nums">
                      <span>{new Date(hit.timestampMs).toLocaleTimeString()}</span>
                      <span>{hit.hostLabel}</span>
                      <span>{hit.sessionId}</span>
                    </div>
                    <div className="log-hit-text">{hit.cleanLine}</div>
                  </div>
                ))}
              </div>
            )}
          </section>
        </div>
      </div>
    </div>
  );
}
