import { useEffect, useRef, useState } from "react";
import type { FormEvent } from "react";
import { invoke } from "@tauri-apps/api/core";
import { useTranslation } from "react-i18next";
import type { ForwardConfig, ForwardKind, ForwardRule } from "../types/portForward";

interface Props {
  sessionId: string;
  destination: string;
  onClose: () => void;
}

export function PortForwardDrawer({ sessionId, destination, onClose }: Props) {
  const { t } = useTranslation();
  const dialog = useRef<HTMLDivElement>(null);
  const closeButton = useRef<HTMLButtonElement>(null);
  const mounted = useRef(false);
  const pending = useRef(false);
  const fetching = useRef<number | null>(null);
  const generation = useRef(0);
  const [rules, setRules] = useState<ForwardRule[]>([]);
  const [loaded, setLoaded] = useState(false);
  const [busy, setBusy] = useState(false);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [kind, setKind] = useState<ForwardKind>("local");
  const [bindAddress, setBindAddress] = useState("127.0.0.1");
  const [bindPort, setBindPort] = useState("0");
  const [targetHost, setTargetHost] = useState("127.0.0.1");
  const [targetPort, setTargetPort] = useState("");
  const [editing, setEditing] = useState(false);
  const [decision, setDecision] = useState<{ id: string; action: "stop" | "delete" } | null>(null);
  const state = error ? "error" : busy || loading ? "loading" : !loaded ? "initial" :
    editing ? "editing" : rules.length ? "ready" : "empty";

  const refresh = async (silent = false) => {
    if (fetching.current === generation.current || pending.current) return;
    const current = generation.current;
    fetching.current = current;
    if (!silent) { setLoading(true); setError(null); }
    try {
      const result = await invoke<ForwardRule[]>("list_port_forwards", { sessionId });
      if (mounted.current && current === generation.current) {
        setRules(result);
        setLoaded(true);
      }
    } catch (reason: unknown) {
      if (mounted.current && current === generation.current) setError(String(reason));
    } finally {
      if (fetching.current === current) fetching.current = null;
      if (mounted.current && !silent && current === generation.current) setLoading(false);
    }
  };

  useEffect(() => {
    mounted.current = true;
    const previous = document.activeElement;
    closeButton.current?.focus();
    void refresh();
    return () => {
      mounted.current = false;
      generation.current += 1;
      if (previous instanceof HTMLElement && previous.isConnected) previous.focus();
    };
  }, [sessionId]);

  useEffect(() => {
    if (error) return;
    const timer = window.setInterval(() => { void refresh(true); }, 1500);
    return () => window.clearInterval(timer);
  }, [sessionId, error]);

  const operate = async (action: "add" | "start" | "stop" | "delete", ruleId?: string, config?: ForwardConfig) => {
    if (pending.current) return;
    pending.current = true;
    generation.current += 1;
    setBusy(true);
    setLoading(false);
    setError(null);
    try {
      if (action === "delete") {
        await invoke("delete_port_forward", { sessionId, ruleId });
        if (mounted.current) setRules((previous) => previous.filter((rule) => rule.id !== ruleId));
      } else {
        const rule = await invoke<ForwardRule>(`${action}_port_forward`, { sessionId, ruleId, config });
        if (mounted.current) {
          setRules((previous) => action === "add" ? [...previous, rule] :
            previous.map((item) => item.id === rule.id ? rule : item));
        }
      }
      if (mounted.current) { setDecision(null); setEditing(false); setLoaded(true); }
    } catch (reason: unknown) {
      if (mounted.current) setError(String(reason));
    } finally {
      pending.current = false;
      if (mounted.current) setBusy(false);
    }
  };

  const submit = (event: FormEvent) => {
    event.preventDefault();
    const port = Number(bindPort);
    const target = Number(targetPort);
    if (!bindPort.trim() || !Number.isInteger(port) || port < 0 || port > 65535 ||
      (kind !== "dynamic" && (!targetPort.trim() || !Number.isInteger(target) || target < 1 || target > 65535))) {
      setError(t("forwardInvalidPorts"));
      return;
    }
    void operate("add", undefined, {
      kind, bindAddress, bindPort: port,
      targetHost: kind === "dynamic" ? null : targetHost,
      targetPort: kind === "dynamic" ? null : target,
    });
  };

  return <div className="modal-backdrop" onKeyDown={(event) => {
    if (event.key === "Escape") {
      event.preventDefault();
      event.stopPropagation();
      if (!pending.current) onClose();
    } else if (event.key === "Tab") {
      const controls = dialog.current?.querySelectorAll<HTMLElement>("button:not(:disabled), input:not(:disabled), select:not(:disabled)");
      if (!controls?.length) { event.preventDefault(); dialog.current?.focus(); return; }
      const first = controls[0], last = controls[controls.length - 1];
      if (event.shiftKey && (document.activeElement === first || document.activeElement === dialog.current)) {
        event.preventDefault(); last.focus();
      } else if (!event.shiftKey && document.activeElement === last) {
        event.preventDefault(); first.focus();
      }
    }
  }}>
    <div className="modal-dialog forward-drawer" role="dialog" aria-modal="true"
      aria-label={t("forwardTitle")} aria-busy={busy || loading} data-state={state} ref={dialog} tabIndex={-1}>
      <div className="forward-heading">
        <h2 className="modal-title">{t("forwardTitle")}</h2>
        <button type="button" className="btn btn-secondary" ref={closeButton} disabled={busy} onClick={onClose}>{t("close")}</button>
      </div>
      <strong>{t("guardrailDestination", { host: destination })}</strong>
      <p>{t("forwardHelp")}</p>
      <form className="form-grid" onSubmit={submit} onChange={() => setEditing(true)}>
        <label className="field-group">
          <span className="field-label">{t("forwardKind")}</span>
          <select className="field-select" value={kind} disabled={busy} onChange={(event) => {
            const value = event.target.value;
            if (value === "local" || value === "remote" || value === "dynamic") setKind(value);
          }}>
            <option value="local">{t("forwardKind_local")}</option>
            <option value="remote">{t("forwardKind_remote")}</option>
            <option value="dynamic">{t("forwardKind_dynamic")}</option>
          </select>
        </label>
        <div className="form-row-2col">
          <label className="field-group"><span className="field-label">{t("forwardBindAddress")}</span>
            <input className="field-input" value={bindAddress} required disabled={busy} spellCheck={false}
              onChange={(event) => setBindAddress(event.target.value)} />
          </label>
          <label className="field-group"><span className="field-label">{t("forwardBindPort")}</span>
            <input className="field-input tabular-nums" type="number" min="0" max="65535" step="1" value={bindPort} required disabled={busy}
              onChange={(event) => setBindPort(event.target.value)} />
          </label>
        </div>
        <p>{t(kind === "remote" ? "forwardRemoteHelp" : "forwardLoopbackHelp")}</p>
        {kind !== "dynamic" && <div className="form-row-2col">
          <label className="field-group"><span className="field-label">{t("forwardTargetHost")}</span>
            <input className="field-input" value={targetHost} required disabled={busy} spellCheck={false}
              onChange={(event) => setTargetHost(event.target.value)} />
          </label>
          <label className="field-group"><span className="field-label">{t("forwardTargetPort")}</span>
            <input className="field-input tabular-nums" type="number" min="1" max="65535" step="1" value={targetPort} required disabled={busy}
              onChange={(event) => setTargetPort(event.target.value)} />
          </label>
        </div>}
        <div className="modal-actions">
          <button type="button" className="btn btn-secondary" disabled={busy || loading} onClick={() => void refresh()}>{t("forwardRefresh")}</button>
          <button type="submit" className="btn btn-primary" disabled={busy || loading}>{t("forwardAdd")}</button>
        </div>
      </form>
      {error && <div className="state-card state-card-error" role="alert">
        {t("forwardFailed", { error })}
        <button type="button" className="btn btn-secondary" disabled={busy || loading} onClick={() => void refresh()}>{t("forwardRefresh")}</button>
      </div>}
      {(busy || loading || !loaded) && <p role="status">{t("forwardLoading")}</p>}
      {loaded && rules.length === 0 && <div className="state-card">{t("forwardEmpty")}</div>}
      <div className="forward-rules">
        {rules.map((rule) => <section key={rule.id} className="state-card" aria-label={rule.id}>
          <div className="forward-heading">
            <strong>{t(`forwardKind_${rule.config.kind}`)}</strong>
            <span>{t(`forwardStatus_${rule.status}`)}</span>
          </div>
          <code className="tabular-nums">
            {t(rule.config.kind === "remote" ? "forwardRemoteBinding" : "forwardBinding",
              { address: rule.config.bindAddress, port: rule.boundPort ?? rule.config.bindPort })}
          </code>
          {rule.config.kind !== "dynamic" && <code className="tabular-nums">
            {t("forwardTarget", { host: rule.config.targetHost, port: rule.config.targetPort })}
          </code>}
          {rule.lastError && <p role="alert">{t("forwardConnectionFailed", { error: rule.lastError })}</p>}
          {decision?.id === rule.id ? <div className="form-grid">
            <p>{t(decision.action === "stop" ? "forwardStopConfirm" : "forwardDeleteConfirm")}</p>
            <div className="modal-actions">
              <button type="button" className="btn btn-secondary" disabled={busy} onClick={() => setDecision(null)}>{t("cancel")}</button>
              <button type="button" className="btn btn-danger" disabled={busy}
                onClick={() => void operate(decision.action, rule.id)}>{t(decision.action === "stop" ? "forwardStop" : "forwardDelete")}</button>
            </div>
          </div> : <div className="modal-actions">
            {rule.status !== "running" && <button type="button" className="btn btn-secondary" disabled={busy}
              onClick={() => void operate("start", rule.id)}>{t("forwardStart")}</button>}
            {rule.status !== "stopped" && <button type="button" className="btn btn-secondary" disabled={busy}
              onClick={() => setDecision({ id: rule.id, action: "stop" })}>{t("forwardStop")}</button>}
            <button type="button" className="btn btn-secondary" disabled={busy || rule.status !== "stopped"}
              onClick={() => setDecision({ id: rule.id, action: "delete" })}>{t("forwardDelete")}</button>
          </div>}
        </section>)}
      </div>
    </div>
  </div>;
}
