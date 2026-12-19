import { useEffect, useId, useRef, useState } from "react";
import { createPortal } from "react-dom";
import { useTranslation } from "react-i18next";
import type { InputResolution, InputReview } from "../types/guardrail";

interface GuardrailModalProps {
  review: InputReview | null;
  inputError: string | null;
  onResolve: (resolution: InputResolution) => Promise<void>;
}

export function GuardrailModal({ review, inputError, onResolve }: GuardrailModalProps) {
  const { t } = useTranslation();
  const titleId = useId();
  const descriptionId = useId();
  const dialogRef = useRef<HTMLDivElement>(null);
  const cancelRef = useRef<HTMLButtonElement>(null);
  const pending = useRef(false);
  const [host, setHost] = useState("");
  const [sanitized, setSanitized] = useState(false);
  const [acknowledged, setAcknowledged] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [sendFailed, setSendFailed] = useState(false);
  const blocked = review?.severity === "block";
  const empty = !!review && !review.hasSendableInput;
  const canSend = !!review && !blocked && !empty && !busy && !sendFailed && acknowledged &&
    (!review.requiresSanitization || sanitized) &&
    (review.severity !== "confirmHost" || host === review.host);
  const state = busy ? "loading" : error || inputError ? "error" : empty ? "empty" :
    canSend || blocked ? "ready" : host || sanitized || acknowledged ? "editing" : "initial";

  useEffect(() => {
    const previous = document.activeElement;
    cancelRef.current?.focus();
    return () => { if (previous instanceof HTMLElement && previous.isConnected) previous.focus(); };
  }, []);

  const resolve = async (cancel: boolean) => {
    if (pending.current || (!cancel && !canSend)) return;
    pending.current = true;
    setBusy(true);
    setError(null);
    try {
      await onResolve({ cancel, confirmedHost: host, applySanitization: sanitized });
    } catch (err: unknown) {
      setError(String(err));
      if (!cancel) setSendFailed(true);
    } finally {
      pending.current = false;
      setBusy(false);
    }
  };

  return createPortal(
    <div className="modal-backdrop" onKeyDown={(event) => {
      if (event.key === "Escape") {
        event.preventDefault();
        event.stopPropagation();
        void resolve(true);
      } else if (event.key === "Tab") {
        const controls = dialogRef.current?.querySelectorAll<HTMLElement>("button:not(:disabled), input:not(:disabled)");
        if (!controls?.length) {
          event.preventDefault();
          dialogRef.current?.focus();
          return;
        }
        const first = controls[0];
        const last = controls[controls.length - 1];
        if (event.shiftKey && (document.activeElement === first || document.activeElement === dialogRef.current)) {
          event.preventDefault();
          last.focus();
        } else if (!event.shiftKey && document.activeElement === last) {
          event.preventDefault();
          first.focus();
        }
      }
    }}>
      <div className="modal-dialog guardrail-dialog" role="dialog" aria-modal="true"
        aria-labelledby={titleId} aria-describedby={descriptionId} aria-busy={busy} data-state={state}
        ref={dialogRef} tabIndex={-1}>
        <h2 className="modal-title" id={titleId}>{t(blocked ? "guardrailBlockedTitle" : "guardrailTitle")}</h2>
        <p id={descriptionId}>{t(inputError ? "guardrailInputErrorHelp" : blocked ? "guardrailBlockedHelp" : "guardrailDescription")}</p>
        {review && <>
          <strong>{t("guardrailDestination", { host: review.host })}</strong>
          <ul className="guardrail-findings">
            {review.findings.map((finding) => <li key={finding}>{t(`guardrailFinding_${finding}`)}</li>)}
          </ul>
          <span className="field-label">{t("guardrailOriginal")}</span>
          <pre className="guardrail-preview" dir="ltr">{review.originalPreview}</pre>
          <span className="field-label">{t("guardrailPreview")}</span>
          <pre className="guardrail-preview" dir="ltr">
            {review.sanitizedPreview.length === 0 ? t("guardrailPreviewEmpty") : review.sanitizedPreview}
          </pre>
          {empty && <p role="status">{t("guardrailEmpty")}</p>}
          {!blocked && !empty && <>
            {review.requiresSanitization && <label className="guardrail-check">
              <input type="checkbox" checked={sanitized} disabled={busy || sendFailed}
                onChange={(event) => setSanitized(event.target.checked)} />
              <span>{t("guardrailApplySanitization")}</span>
            </label>}
            <label className="guardrail-check">
              <input type="checkbox" checked={acknowledged} disabled={busy || sendFailed}
                onChange={(event) => setAcknowledged(event.target.checked)} />
              <span>{t("guardrailAcknowledge")}</span>
            </label>
            {review.severity === "confirmHost" && <label className="field-group">
              <span className="field-label">{t("guardrailConfirmHost", { host: review.host })}</span>
              <input className="field-input" value={host} autoComplete="off" spellCheck={false}
                disabled={busy || sendFailed} onChange={(event) => setHost(event.target.value)} />
            </label>}
          </>}
        </>}
        {(error || inputError) && <div className="state-card state-card-error" role="alert">
          {error ? t("guardrailError", { error }) : inputError}
        </div>}
        {busy && <span role="status">{t("guardrailProcessing")}</span>}
        <div className="modal-actions">
          <button type="button" className="btn btn-secondary" ref={cancelRef} disabled={busy}
            onClick={() => void resolve(true)}>{t(blocked || inputError || empty ? "close" : "cancel")}</button>
          {review && !blocked && !empty && <button type="button" className="btn btn-danger"
            disabled={!canSend} onClick={() => void resolve(false)}>{t("guardrailSend")}</button>}
        </div>
      </div>
    </div>,
    document.body,
  );
}
