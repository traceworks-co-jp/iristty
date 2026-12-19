import { useCallback, useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { useTranslation } from "react-i18next";
import type { ConnectionProfile, ConnectionProfileInput } from "../types/session";

interface ConnectionProfilePickerProps {
  kind: ConnectionProfile["kind"];
  createInput: (metadata: { id?: string; name: string }) => ConnectionProfileInput | null;
  onSelect: (profile: ConnectionProfile | null) => void;
  onSaved: (profile: ConnectionProfile) => void;
  onBusyChange: (busy: boolean) => void;
}

type ViewState = "initial" | "editing" | "loading" | "empty" | "error" | "ready";

export function ConnectionProfilePicker({
  kind, createInput, onSelect, onSaved, onBusyChange,
}: ConnectionProfilePickerProps) {
  const { t } = useTranslation();
  const [profiles, setProfiles] = useState<ConnectionProfile[]>([]);
  const [selectedId, setSelectedId] = useState("");
  const [name, setName] = useState("");
  const [state, setState] = useState<ViewState>("loading");
  const [busy, setBusy] = useState(true);
  const [loadFailed, setLoadFailed] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  const [confirmDelete, setConfirmDelete] = useState(false);
  const pending = useRef(false);
  const loadVersion = useRef(0);

  useEffect(() => onBusyChange(busy), [busy, onBusyChange]);

  const load = useCallback(async () => {
    const version = ++loadVersion.current;
    pending.current = true;
    setBusy(true);
    setState("loading");
    setError(null);
    try {
      const all = await invoke<ConnectionProfile[]>("list_connection_profiles");
      if (version !== loadVersion.current) return;
      const matching = all.filter((profile) => profile.kind === kind);
      setProfiles(matching);
      setLoadFailed(false);
      setState(matching.length ? "initial" : "empty");
    } catch (err: unknown) {
      if (version !== loadVersion.current) return;
      setLoadFailed(true);
      setError(String(err));
      setState("error");
    } finally {
      if (version === loadVersion.current) {
        pending.current = false;
        setBusy(false);
      }
    }
  }, [kind]);

  useEffect(() => {
    void load();
    return () => { loadVersion.current += 1; };
  }, [load]);

  const save = async () => {
    if (pending.current) return;
    setNotice(null);
    if (!name.trim()) {
      setError(t("profileNameRequired"));
      setState("error");
      return;
    }
    const input = createInput({ id: selectedId || undefined, name: name.trim() });
    if (!input) return;
    pending.current = true;
    setBusy(true);
    setError(null);
    setState("loading");
    try {
      const saved = await invoke<ConnectionProfile>("upsert_connection_profile", { profile: input });
      setProfiles((previous) => [
        ...previous.filter((profile) => profile.id !== saved.id),
        saved,
      ]);
      setSelectedId(saved.id);
      setName(saved.name);
      setConfirmDelete(false);
      onSaved(saved);
      setNotice(t("profileSaved"));
      setState("ready");
    } catch (err: unknown) {
      setError(String(err));
      setState("error");
    } finally {
      pending.current = false;
      setBusy(false);
    }
  };

  const remove = async () => {
    if (pending.current || !selectedId) return;
    pending.current = true;
    setBusy(true);
    setError(null);
    setNotice(null);
    setState("loading");
    try {
      await invoke("delete_connection_profile", { id: selectedId });
      const remaining = profiles.filter((profile) => profile.id !== selectedId);
      setProfiles(remaining);
      setSelectedId("");
      setName("");
      setConfirmDelete(false);
      onSelect(null);
      setNotice(t("profileDeleted"));
      setState(remaining.length ? "initial" : "empty");
    } catch (err: unknown) {
      setError(String(err));
      setState("error");
    } finally {
      pending.current = false;
      setBusy(false);
    }
  };

  return (
    <section className="profile-controls" aria-label={t("profilesHeading")} aria-busy={busy} data-state={state}>
      <label className="field-group">
        <span className="field-label">{t("profileSelect")}</span>
        <select
          className="field-select"
          value={selectedId}
          disabled={busy || loadFailed}
          onChange={(event) => {
            const profile = profiles.find((item) => item.id === event.target.value) ?? null;
            setSelectedId(profile?.id ?? "");
            setName(profile?.name ?? "");
            setError(null);
            setNotice(null);
            setConfirmDelete(false);
            setState("editing");
            onSelect(profile);
          }}
        >
          <option value="">{t("profileNew")}</option>
          {profiles.map((profile) => (
            <option key={profile.id} value={profile.id}>{profile.name}</option>
          ))}
        </select>
      </label>
      {state === "loading" && <span role="status">{t("profileLoading")}</span>}
      {state === "empty" && <span>{t("profilesEmpty")}</span>}
      {error && (
        <div className="state-card state-card-error" role="alert">
          <span>{t("profileOperationFailed", { error })}</span>
          {loadFailed && (
            <button type="button" className="btn btn-secondary" disabled={busy} onClick={() => void load()}>
              {t("profileRetryLoad")}
            </button>
          )}
        </div>
      )}
      {notice && <span role="status">{notice}</span>}
      <label className="field-group">
        <span className="field-label">{t("profileName")}</span>
        <input
          className="field-input"
          value={name}
          disabled={busy}
          onChange={(event) => {
            setName(event.target.value);
            setNotice(null);
            setState("editing");
          }}
        />
      </label>
      <span>{t("profileNoSecrets")}</span>
      <div className="profile-actions">
        <button type="button" className="btn btn-secondary" disabled={busy || loadFailed} onClick={() => void save()}>
          {t("profileSave")}
        </button>
        {selectedId && !confirmDelete && (
          <button type="button" className="btn btn-secondary" disabled={busy} onClick={() => setConfirmDelete(true)}>
            {t("profileDelete")}
          </button>
        )}
      </div>
      {confirmDelete && (
        <div className="state-card">
          <span>{t("profileDeleteConfirm", { name: profiles.find((profile) => profile.id === selectedId)?.name ?? name })}</span>
          <div className="profile-actions">
            <button type="button" className="btn btn-secondary" disabled={busy} onClick={() => setConfirmDelete(false)}>
              {t("cancel")}
            </button>
            <button type="button" className="btn btn-danger" disabled={busy} onClick={() => void remove()}>
              {t("profileDelete")}
            </button>
          </div>
        </div>
      )}
    </section>
  );
}
