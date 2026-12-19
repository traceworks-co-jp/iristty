import { Channel, invoke } from "@tauri-apps/api/core";
import { basename } from "@tauri-apps/api/path";
import { open as openDialog } from "@tauri-apps/plugin-dialog";
import { useEffect, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import type { SftpDirectory, SftpEntry, SftpMutation, SftpSaveReview } from "../types/sftp";
import { directoryBreadcrumbs, formatFileSize } from "./sftpPresentation";

interface Props {
  sessionId: string | null;
  tabId: string;
  hidden: boolean;
  onDirtyChange: (tabId: string, dirty: boolean) => void;
}

interface Editor {
  path: string;
  original: string;
  content: string;
}

type Action = "mkdir" | "rename" | "chmod";
type TransferDirection = "upload" | "download";

function join(directory: string, name: string): string {
  return directory ? `${directory}/${name}` : name;
}

export function SftpSidebar({ sessionId, tabId, hidden, onDirtyChange }: Props) {
  const { t, i18n } = useTranslation();
  const [open, setOpen] = useState(false);
  const [boundaryNotice, setBoundaryNotice] = useState(true);
  const [boundaryOpen, setBoundaryOpen] = useState(false);
  const [path, setPath] = useState("");
  const [canonicalPath, setCanonicalPath] = useState<string | null>(null);
  const [entries, setEntries] = useState<SftpEntry[] | null>(null);
  const [selected, setSelected] = useState<SftpEntry | null>(null);
  const [busy, setBusy] = useState(false);
  const pending = useRef(false);
  const mounted = useRef(false);
  const generation = useRef(0);
  const transferRef = useRef<string | null>(null);
  const cancelRequested = useRef(false);
  const reviewRef = useRef<SftpSaveReview | null>(null);
  const downloadPanel = useRef<HTMLDetailsElement>(null);
  const actionPanel = useRef<HTMLDetailsElement>(null);
  const actionInput = useRef<HTMLInputElement>(null);
  const [error, setError] = useState<string | null>(null);
  const [downloadFolder, setDownloadFolder] = useState("");
  const [downloadName, setDownloadName] = useState("");
  const [uploadPath, setUploadPath] = useState("");
  const [dialogOpen, setDialogOpen] = useState(false);
  const [remoteName, setRemoteName] = useState("");
  const [transferError, setTransferError] = useState<{ direction: TransferDirection; message: string } | null>(null);
  const [downloadComplete, setDownloadComplete] = useState<{ path: string; folder: string; bytes: number; elapsedMs: number } | null>(null);
  const [folderError, setFolderError] = useState<string | null>(null);
  const [openingFolder, setOpeningFolder] = useState(false);
  const [action, setAction] = useState<Action>("mkdir");
  const [actionValue, setActionValue] = useState("");
  const [confirmDelete, setConfirmDelete] = useState(false);
  const [editor, setEditor] = useState<Editor | null>(null);
  const [review, setReview] = useState<SftpSaveReview | null>(null);
  const [host, setHost] = useState("");
  const [discard, setDiscard] = useState(false);
  const [transfer, setTransfer] = useState<{ id: string; direction: TransferDirection; name: string; bytes: number; total: number | null } | null>(null);
  const formatSize = (bytes: number) => formatFileSize(bytes, i18n.resolvedLanguage ?? "en");

  useEffect(() => {
    mounted.current = true;
    generation.current += 1;
    pending.current = false;
    setBusy(false);
    setPath("");
    setCanonicalPath(null);
    setEntries(null);
    setSelected(null);
    setError(null);
    setTransferError(null);
    setReview(null);
    reviewRef.current = null;
    setTransfer(null);
    transferRef.current = null;
    return () => {
      mounted.current = false;
      generation.current += 1;
      const active = transferRef.current;
      if (active && sessionId) void invoke("sftp_cancel_transfer", { sessionId, transferId: active })
        .catch((reason: unknown) => console.error("SFTP cancellation failed", reason));
      const pendingReview = reviewRef.current;
      if (pendingReview && sessionId) void invoke("sftp_resolve_save", {
        sessionId, reviewId: pendingReview.id, approve: false, host: "",
      }).catch((reason: unknown) => console.error("SFTP review cancellation failed", reason));
    };
  }, [sessionId]);

  useEffect(() => {
    onDirtyChange(tabId, !!editor && editor.content !== editor.original);
    return () => onDirtyChange(tabId, false);
  }, [editor, onDirtyChange, tabId]);

  const chooseLocalPath = async (directory: boolean) => {
    if (dialogOpen) return;
    setDialogOpen(true);
    setError(null);
    try {
      const chosen = await openDialog({ directory, multiple: false });
      if (chosen) {
        if (directory) {
          setDownloadFolder(chosen);
        } else {
          setUploadPath(chosen);
          setRemoteName("");
        }
      }
    } catch (reason: unknown) {
      setError(t("sftpDialogError", { error: String(reason) }));
    } finally {
      setDialogOpen(false);
    }
  };

  const execute = async <T,>(work: () => Promise<T>, onError?: (message: string) => void): Promise<T | undefined> => {
    if (pending.current) return undefined;
    if (!sessionId) { setError(t("sftpDisconnected")); return undefined; }
    const current = generation.current;
    pending.current = true;
    setBusy(true);
    setError(null);
    try {
      const result = await work();
      return mounted.current && current === generation.current ? result : undefined;
    } catch (reason: unknown) {
      if (mounted.current && current === generation.current) {
        const message = String(reason) === "local upload path must refer to a file, not a directory"
          ? t("sftpUploadNeedsFile")
          : String(reason) === "local destination already exists" || String(reason) === "destination already exists"
            ? t("sftpDestinationExists") : String(reason) === "invalid local filename"
              ? t("sftpInvalidLocalName") : String(reason);
        if (onError) onError(message);
        else setError(message);
      }
      return undefined;
    } finally {
      if (current === generation.current) {
        pending.current = false;
        if (mounted.current) setBusy(false);
      }
    }
  };

  const list = async (directory: string) => {
    const result = await execute(() => invoke<SftpDirectory>("sftp_list", { sessionId, path: directory }));
    if (result && mounted.current) {
      setPath(directory);
      setCanonicalPath(result.canonicalPath);
      setEntries(result.entries);
      setSelected(null);
      setDownloadName("");
      setConfirmDelete(false);
    }
  };

  useEffect(() => {
    if (sessionId && open) void list("");
  }, [sessionId]);

  const toggle = () => {
    if (open && editor && editor.content !== editor.original) {
      setDiscard(true);
      return;
    }
    if (!open) {
      setOpen(true);
      void list(path);
    } else {
      setOpen(false);
    }
  };

  const mutate = async (mutation: SftpMutation) => {
    const result = await execute(async () => {
      await invoke("sftp_mutate", { sessionId, action: mutation });
      return true;
    });
    if (result && mounted.current) {
      setConfirmDelete(false);
      setActionValue("");
      await list(path);
    }
  };

  const submitAction = () => {
    if (!actionValue) return;
    if (action === "mkdir") {
      void mutate({ kind: "mkdir", path: join(path, actionValue) });
    } else if (action === "rename" && selected) {
      void mutate({ kind: "rename", from: join(path, selected.name), to: join(path, actionValue) });
    } else if (action === "chmod" && selected) {
      if (!/^[0-7]{3,4}$/.test(actionValue)) {
        setError(t("sftpInvalidMode"));
        return;
      }
      void mutate({ kind: "chmod", path: join(path, selected.name), mode: parseInt(actionValue, 8) });
    }
  };

  const readFile = async () => {
    if (!selected || editor) return;
    const file = join(path, selected.name);
    const content = await execute(() => invoke<string>("sftp_read", { sessionId, path: file }));
    if (content !== undefined && mounted.current) setEditor({ path: file, original: content, content });
  };

  const openDirectory = async () => {
    if (!selected) return;
    const directory = join(path, selected.name);
    const stat = await execute(() => invoke<SftpEntry>("sftp_stat", { sessionId, path: directory }));
    if (stat?.kind === "directory") await list(directory);
    else if (stat && mounted.current) setError(t("sftpNotDirectory"));
  };

  const prepareSave = async () => {
    if (!editor || reviewRef.current) return;
    const result = await execute(() => invoke<SftpSaveReview>("sftp_prepare_save", {
      sessionId, path: editor.path, original: editor.original, content: editor.content,
    }));
    if (result && mounted.current) {
      reviewRef.current = result;
      setReview(result);
      setHost("");
    } else if (result) {
      void invoke("sftp_resolve_save", { sessionId, reviewId: result.id, approve: false, host: "" })
        .catch((reason: unknown) => console.error("SFTP review cancellation failed", reason));
    }
  };

  const resolveSave = async (approve: boolean) => {
    if (!review || !editor) return;
    const current = generation.current;
    const result = await execute(async () => {
      await invoke("sftp_resolve_save", { sessionId, reviewId: review.id, approve, host });
      return true;
    });
    if (result && mounted.current && current === generation.current) {
      reviewRef.current = null;
      setReview(null);
      if (approve) setEditor({ ...editor, original: editor.content });
    } else if (approve && mounted.current && current === generation.current) {
      // Failed host confirmation keeps the review; all other errors may consume it.
      if (!review.requireHost || host === review.destination) {
        reviewRef.current = null;
        setReview(null);
      }
    }
  };

  const startTransfer = async (direction: TransferDirection) => {
    if (!sessionId || dialogOpen || transferRef.current ||
      (direction === "upload" ? !uploadPath : !downloadFolder || !downloadName || !selected || selected.kind === "directory")) return;
    const current = generation.current;
    const started = performance.now();
    const id = crypto.randomUUID();
    let name = direction === "upload" ? remoteName || t("sftpUploadTitle") : selected!.name;
    const total = direction === "download" && selected?.kind === "file" && selected.size !== null && selected.size > 0
      ? selected.size : null;
    const progress = new Channel<number>();
    cancelRequested.current = false;
    progress.onmessage = (bytes) => {
      if (mounted.current && transferRef.current === id) setTransfer({ id, direction, name, bytes, total });
      if (cancelRequested.current && transferRef.current === id) {
        cancelRequested.current = false;
        void invoke("sftp_cancel_transfer", { sessionId, transferId: id })
          .catch((reason: unknown) => {
            if (mounted.current && current === generation.current) setError(String(reason));
          });
      }
    };
    transferRef.current = id;
    setTransfer({ id, direction, name, bytes: 0, total });
    setTransferError(null);
    if (direction === "download") {
      setDownloadComplete(null);
      setFolderError(null);
    }
    const result = await execute(async () => {
      if (direction === "upload" && !remoteName) {
        name = await basename(uploadPath);
        if (!name || name === "." || name === "..") throw new Error(t("sftpUploadNeedsFile"));
        if (mounted.current && current === generation.current) setTransfer({ id, direction, name, bytes: 0, total });
      }
      const remote = join(path, name);
      const local = direction === "download"
        ? await invoke<string>("sftp_download_destination", { local: downloadFolder, filename: downloadName })
        : uploadPath;
      const bytes = await invoke<number>("sftp_transfer", { sessionId, transferId: id, direction, remote, local, exactLocal: true, progress });
      return { bytes, local };
    }, (message) => setTransferError({ direction, message }));
    if (transferRef.current === id) transferRef.current = null;
    if (mounted.current && current === generation.current) {
      setTransfer(null);
      if (result !== undefined && direction === "download") {
        setDownloadComplete({ path: result.local, folder: downloadFolder, bytes: result.bytes, elapsedMs: Math.round(performance.now() - started) });
      } else if (result !== undefined) {
        await list(path);
      }
    }
  };

  const openDownloadFolder = async () => {
    if (!downloadComplete || openingFolder) return;
    setOpeningFolder(true);
    setFolderError(null);
    try {
      await invoke("sftp_open_download_folder", { folder: downloadComplete.folder });
    } catch (reason: unknown) {
      setFolderError(String(reason));
    } finally {
      setOpeningFolder(false);
    }
  };

  const cancelTransfer = async () => {
    if (!sessionId || !transferRef.current) return;
    const current = generation.current;
    cancelRequested.current = true;
    try {
      await invoke("sftp_cancel_transfer", { sessionId, transferId: transferRef.current });
      if (current === generation.current) cancelRequested.current = false;
    } catch (reason: unknown) {
      if (String(reason) !== "transfer is no longer active" && mounted.current && current === generation.current) setError(String(reason));
    }
  };

  const showDownload = () => {
    if (downloadPanel.current) {
      downloadPanel.current.open = true;
      downloadPanel.current.scrollIntoView({ block: "nearest" });
      downloadPanel.current.querySelector<HTMLInputElement>("input")?.focus();
    }
  };

  const showRename = (entry: SftpEntry) => {
    setAction("rename");
    setActionValue(entry.name);
    if (actionPanel.current) actionPanel.current.open = true;
    requestAnimationFrame(() => actionInput.current?.focus());
  };

  return <section className="sftp-section" hidden={hidden} aria-label={t("sftpTitle")}>
    <button type="button" className="sftp-section-toggle" disabled={busy || !!review} aria-expanded={open} onClick={toggle}>
      <span>{t("sftpTitle")}</span><span aria-hidden="true">{open ? "▾" : "▸"}</span>
    </button>
    {open && <div className="sftp-content" aria-busy={busy}>
      {!sessionId && <div className="state-card state-card-warning" role="status">{t("sftpDisconnected")}</div>}
      <div className="sftp-heading sftp-toolbar">
        <nav className="sftp-breadcrumbs" aria-label={t("sftpBreadcrumbs")} title={canonicalPath ?? undefined}>
          <button type="button" className="sftp-breadcrumb" aria-current={!path ? "location" : undefined}
            disabled={busy || !sessionId} onClick={() => void list("")}>{t("sftpHome")}</button>
          {directoryBreadcrumbs(path).map((crumb) => <span className="sftp-breadcrumb-part" key={crumb.path}>
            <span className="sftp-breadcrumb-separator" aria-hidden="true">/</span>
            <button type="button" className="sftp-breadcrumb" title={crumb.name}
              aria-current={crumb.path === path ? "location" : undefined}
              disabled={busy || !sessionId} onClick={() => void list(crumb.path)}>{crumb.name}</button>
          </span>)}
        </nav>
        <button type="button" className="sftp-icon-btn" disabled={busy || !path || !sessionId}
          aria-label={t("sftpUp")} title={t("sftpUp")}
          onClick={() => void list(path.includes("/") ? path.slice(0, path.lastIndexOf("/")) : "")}>↑</button>
        <button type="button" className="sftp-icon-btn" disabled={busy || !sessionId}
          aria-label={t("sftpRefresh")} title={t("sftpRefresh")} onClick={() => void list(path)}>↻</button>
        <button type="button" className="sftp-icon-btn" aria-label={t("sftpBoundaryInfo")}
          aria-expanded={boundaryOpen} aria-controls={`sftp-boundary-${tabId}`}
          title={t("sftpBoundaryInfo")} onClick={() => setBoundaryOpen(!boundaryOpen)}>ⓘ</button>
      </div>
      {canonicalPath && <p className="sftp-resolved-path" title={canonicalPath}>
        {t("sftpResolvedPath", { path: canonicalPath })}
      </p>}
      {boundaryNotice && <div className="sftp-boundary-note">
        <span>{t("sftpBoundaryShort")}</span>
        <button type="button" className="sftp-icon-btn" aria-label={t("sftpDismissNotice")} title={t("sftpDismissNotice")} onClick={() => setBoundaryNotice(false)}>×</button>
      </div>}
      {boundaryOpen && <div id={`sftp-boundary-${tabId}`} className="state-card">{t("sftpBoundary")}</div>}
      {error && <div className="state-card state-card-error" role="alert">
        <span>{t("sftpError", { error })}</span>
        <button type="button" className="btn btn-secondary" disabled={busy || !sessionId} onClick={() => void list(path)}>{t("sftpRefresh")}</button>
      </div>}
      {busy && !transfer && <p role="status">{t("sftpLoading")}</p>}
      {entries && entries.length === 0 && <p>{t("sftpEmpty")}</p>}
      {entries && <div className="sftp-list">
        {entries.map((entry) => <div key={entry.name} className="sftp-entry" data-active={selected?.name === entry.name}>
          <button type="button" className="sftp-entry-main" disabled={busy || !sessionId}
            aria-pressed={selected?.name === entry.name} title={entry.name}
            onClick={() => {
              if (selected?.name !== entry.name && action === "rename") setActionValue(entry.name);
              setSelected(entry); setDownloadName(entry.name); setConfirmDelete(false);
            }}
            onDoubleClick={() => { if (entry.kind === "directory") void list(join(path, entry.name)); }}>
            <span className="sftp-entry-icon" aria-hidden="true">{entry.kind === "directory" ? "▸" : entry.kind === "symlink" ? "↗" : "·"}</span>
            <span className="sftp-entry-name">{entry.name}</span>
            {entry.size !== null && entry.kind !== "directory" && <span className="sftp-entry-size tabular-nums" title={t("sftpExactBytes", { bytes: entry.size })}>{formatSize(entry.size)}</span>}
            {selected?.name === entry.name && <span className="sftp-selection-mark" aria-hidden="true">✓</span>}
          </button>
          {selected?.name === entry.name && <div className="sftp-row-actions" aria-label={t("sftpSelectedActions", { name: entry.name })}>
            {entry.kind === "directory" && <button type="button" className="sftp-row-action" disabled={busy || !sessionId} onClick={() => void list(join(path, entry.name))}>{t("sftpOpen")}</button>}
            {entry.kind === "symlink" && <button type="button" className="sftp-row-action" disabled={busy || !sessionId} onClick={() => void openDirectory()}>{t("sftpOpenDirectory")}</button>}
            {entry.kind !== "directory" && <>
              <button type="button" className="sftp-row-action" disabled={busy || !sessionId} onClick={showDownload}><span aria-hidden="true">↓</span>{t("sftpDownloadShort")}</button>
              <button type="button" className="sftp-row-action" disabled={busy || !sessionId || !!editor} onClick={() => void readFile()}><span aria-hidden="true">✎</span>{t("sftpEditShort")}</button>
            </>}
            <button type="button" className="sftp-row-action" disabled={busy || !sessionId} onClick={() => showRename(entry)}><span aria-hidden="true">↪</span>{t("sftpRenameShort")}</button>
            <button type="button" className="sftp-row-action sftp-row-action-danger" disabled={busy || !sessionId} onClick={() => setConfirmDelete(true)}><span aria-hidden="true">×</span>{t("sftpRemove")}</button>
          </div>}
        </div>)}
      </div>}
      {selected && confirmDelete && <div className="state-card state-card-warning">
        <span>{t("sftpRemoveConfirm", { name: selected.name })}</span>
        <span>{t("sftpBoundaryShort")}</span>
        <button type="button" className="btn btn-secondary" disabled={busy} onClick={() => setConfirmDelete(false)}>{t("cancel")}</button>
        <button type="button" className="btn btn-danger" disabled={busy}
          onClick={() => void mutate({ kind: "remove", path: join(path, selected.name) })}>{t("sftpRemove")}</button>
      </div>}
      {transfer && <section className="sftp-transfer-queue" aria-label={t("sftpTransferQueue")}>
        <strong>{t("sftpTransferQueue")}</strong>
        <div className="sftp-queue-row">
          <div className="sftp-queue-info">
            <span className="sftp-entry-name" title={transfer.name}>{transfer.direction === "download" ? "↓" : "↑"} {transfer.name}</span>
            <span className="tabular-nums" role="status">{t("sftpProgressCompact", { size: formatSize(transfer.bytes) })}</span>
          </div>
          <button type="button" className="sftp-row-action" onClick={() => void cancelTransfer()}>{t("cancel")}</button>
        </div>
        {transfer.total === null
          ? <progress aria-label={t("sftpTransferQueue")} />
          : <progress aria-label={t("sftpTransferQueue")} max={transfer.total} value={Math.min(transfer.bytes, transfer.total)} />}
      </section>}
      <details className="sftp-disclosure" ref={actionPanel}>
      <summary>{t("sftpAction")}</summary>
      <div className="sftp-disclosure-content">
      <label className="field-group"><span className="field-label">{t("sftpAction")}</span>
        <select className="field-select" value={action} disabled={busy} onChange={(event) => {
          const value = event.target.value;
          if (value === "mkdir" || value === "rename" || value === "chmod") { setAction(value); setActionValue(""); }
        }}>
          <option value="mkdir">{t("sftpMkdir")}</option>
          <option value="rename">{t("sftpRename")}</option>
          <option value="chmod">{t("sftpChmod")}</option>
        </select>
      </label>
      <label className="field-group"><span className="field-label">{t(action === "chmod" ? "sftpMode" : "sftpName")}</span>
        <input ref={actionInput} className="field-input" value={actionValue} disabled={busy} onChange={(event) => setActionValue(event.target.value)} />
      </label>
      <button type="button" className="btn btn-secondary" disabled={busy || !sessionId || !actionValue || (action !== "mkdir" && !selected)}
        onClick={submitAction}>{t("sftpApply")}</button>
      </div>
      </details>
      <details className="sftp-disclosure" ref={downloadPanel}>
        <summary>{t("sftpDownloadTitle")}</summary>
        <section className="sftp-transfer-section sftp-disclosure-content" aria-label={t("sftpDownloadTitle")}>
        <div className="field-group">
          <label className="field-label" htmlFor={`sftp-folder-${tabId}`}>{t("sftpDownloadFolder")}</label>
          <div className="sftp-local-path-row">
            <input id={`sftp-folder-${tabId}`} className="field-input" value={downloadFolder} disabled={busy || dialogOpen} onChange={(event) => setDownloadFolder(event.target.value)} />
            <button type="button" className="btn btn-secondary" disabled={busy || dialogOpen} onClick={() => void chooseLocalPath(true)}>{t("sftpChooseFolder")}</button>
          </div>
        </div>
        <label className="field-group"><span className="field-label">{t("sftpDownloadName")}</span>
          <input className="field-input" value={downloadName} disabled={busy} onChange={(event) => setDownloadName(event.target.value)} />
        </label>
        <p>{t("sftpNoOverwrite")}</p>
        <button type="button" className="btn btn-secondary" disabled={busy || dialogOpen || !sessionId || !downloadFolder || !downloadName || !selected || selected.kind === "directory"} onClick={() => void startTransfer("download")}>{t("sftpDownload")}</button>
      </section>
      </details>
      {downloadComplete && <div className="state-card sftp-complete" role="status">
        <strong>{t("sftpDownloadComplete")}</strong>
        <span className="sftp-path">{t("sftpSavedPath", { path: downloadComplete.path })}</span>
        <span className="tabular-nums">{t("sftpTransferDetailsCompact", { size: formatSize(downloadComplete.bytes), seconds: (downloadComplete.elapsedMs / 1000).toFixed(2) })}</span>
        {folderError && <span role="alert">{t("sftpOpenFolderError", { error: folderError })}</span>}
        <button type="button" className="btn btn-secondary" disabled={openingFolder} onClick={() => void openDownloadFolder()}>{t("sftpOpenFolder")}</button>
      </div>}
      <details className="sftp-disclosure">
        <summary>{t("sftpUploadTitle")}</summary>
        <section className="sftp-transfer-section sftp-disclosure-content" aria-label={t("sftpUploadTitle")}>
        <div className="field-group">
          <label className="field-label" htmlFor={`sftp-upload-${tabId}`}>{t("sftpUploadSource")}</label>
          <div className="sftp-local-path-row">
            <input id={`sftp-upload-${tabId}`} className="field-input" value={uploadPath} disabled={busy || dialogOpen} onChange={(event) => setUploadPath(event.target.value)} />
            <button type="button" className="btn btn-secondary" disabled={busy || dialogOpen} onClick={() => void chooseLocalPath(false)}>{t("sftpChooseFile")}</button>
          </div>
        </div>
        <label className="field-group"><span className="field-label">{t("sftpUploadNameOptional")}</span>
          <input className="field-input" value={remoteName} placeholder={t("sftpUploadDefaultName")} disabled={busy} onChange={(event) => setRemoteName(event.target.value)} />
        </label>
        <button type="button" className="btn btn-secondary" disabled={busy || dialogOpen || !sessionId || !uploadPath} onClick={() => void startTransfer("upload")}>{t("sftpUpload")}</button>
      </section>
      </details>
      {transferError && <div className="state-card state-card-error" role="alert">
        <strong>{t("sftpTransferError")}</strong>
        <span>{transferError.message}</span>
        <span>{t("sftpTransferRecovery")}</span>
        <button type="button" className="btn btn-secondary" disabled={busy || dialogOpen || !sessionId ||
          (transferError.direction === "download" ? !selected || selected.kind === "directory" || !downloadFolder || !downloadName : !uploadPath)}
          onClick={() => void startTransfer(transferError.direction)}>{t("sftpRetryTransfer")}</button>
      </div>}
      {editor && <section className="state-card" aria-label={t("sftpEditor")}>
        <strong className="sftp-path">{editor.path}</strong>
        <p>{t("sftpEditLimit")}</p>
        <label className="field-group"><span className="field-label">{t("sftpEditor")}</span>
          <textarea className="field-input sftp-editor" disabled={busy || !!review} value={editor.content}
            onChange={(event) => setEditor({ ...editor, content: event.target.value })} />
        </label>
        {review ? <div className="state-card state-card-warning">
          <p>{t("sftpSaveConfirm")}</p>
          <p>{t("sftpBoundaryShort")}</p>
          <strong>{review.destination}</strong>
          {review.requireHost && <label className="field-group"><span className="field-label">{t("sftpConfirmHost")}</span>
            <input className="field-input" value={host} disabled={busy} onChange={(event) => setHost(event.target.value)} />
          </label>}
          <button type="button" className="btn btn-secondary" disabled={busy} onClick={() => void resolveSave(false)}>{t("cancel")}</button>
          <button type="button" className="btn btn-primary" disabled={busy || (review.requireHost && host !== review.destination)}
            onClick={() => void resolveSave(true)}>{t("sftpConfirmSave")}</button>
        </div> : <div className="sftp-actions">
          <button type="button" className="btn btn-secondary" disabled={busy} onClick={() => {
            if (editor.content !== editor.original) setDiscard(true);
            else setEditor(null);
          }}>{t("close")}</button>
          <button type="button" className="btn btn-primary" disabled={busy || !sessionId || editor.content === editor.original} onClick={() => void prepareSave()}>{t("sftpSave")}</button>
        </div>}
      </section>}
      {discard && <div className="state-card state-card-warning" role="alert">
        <span>{t("sftpDiscard")}</span>
        <button type="button" className="btn btn-secondary" onClick={() => setDiscard(false)}>{t("cancel")}</button>
        <button type="button" className="btn btn-danger" onClick={() => { setDiscard(false); setEditor(null); }}>{t("sftpDiscardAction")}</button>
      </div>}
    </div>}
  </section>;
}
