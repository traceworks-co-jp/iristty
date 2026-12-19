import { FormEvent, useState } from "react";
import { useTranslation } from "react-i18next";
import { ConnectionProfilePicker } from "./ConnectionProfilePicker";
import type { ConnectionProfile, ConnectionProfileInput, EnvironmentTag, SshConnectionDraft } from "../types/session";

interface SshConnectModalProps {
  onSubmit: (draft: SshConnectionDraft, profileId?: string) => void;
  onCancel: () => void;
}

export function SshConnectModal({ onSubmit, onCancel }: SshConnectModalProps) {
  const { t } = useTranslation();
  const [host, setHost] = useState("");
  const [port, setPort] = useState("22");
  const [username, setUsername] = useState("");
  const [environment, setEnvironment] = useState<EnvironmentTag>("development");
  const [authKind, setAuthKind] = useState<"password" | "privateKey">("password");
  const [password, setPassword] = useState("");
  const [privateKeyPath, setPrivateKeyPath] = useState("");
  const [passphrase, setPassphrase] = useState("");
  const [validationError, setValidationError] = useState<string | null>(null);
  const [profileId, setProfileId] = useState<string | undefined>();
  const [profileBusy, setProfileBusy] = useState(true);
  const [cols, setCols] = useState("120");
  const [rows, setRows] = useState("32");
  const [verifiedHost, setVerifiedHost] = useState<{ host: string; port: number; fingerprint: string } | null>(null);

  const readDraft = (): SshConnectionDraft | null => {
    const parsedPort = Number(port);
    if (!host.trim() || !username.trim() || !Number.isInteger(parsedPort) || parsedPort < 1 || parsedPort > 65535) {
      setValidationError(t("sshValidationRequired"));
      return null;
    }
    if (authKind === "privateKey" && !privateKeyPath.trim()) {
      setValidationError(t("sshValidationKeyRequired"));
      return null;
    }
    const parsedCols = Number(cols);
    const parsedRows = Number(rows);
    if (![parsedCols, parsedRows].every((value) => Number.isInteger(value) && value >= 1 && value <= 65535)) {
      setValidationError(t("sshValidationDimensions"));
      return null;
    }

    setValidationError(null);
    return {
      host: host.trim(),
      port: parsedPort,
      username: username.trim(),
      authKind,
      password: authKind === "password" ? password : undefined,
      privateKeyPath: authKind === "privateKey" ? privateKeyPath.trim() : undefined,
      passphrase: authKind === "privateKey" && passphrase ? passphrase : undefined,
      environment,
      cols: parsedCols,
      rows: parsedRows,
      trustFingerprintSha256: verifiedHost?.host === host.trim() && verifiedHost.port === parsedPort
        ? verifiedHost.fingerprint : undefined,
    };
  };

  const selectProfile = (profile: ConnectionProfile | null) => {
    if (profile && profile.kind !== "ssh") return;
    setProfileId(profile?.id);
    setHost(profile?.host ?? "");
    setPort(String(profile?.port ?? 22));
    setUsername(profile?.username ?? "");
    setEnvironment(profile?.environment ?? "development");
    setAuthKind(profile?.authKind ?? "password");
    setPrivateKeyPath(profile?.privateKeyPath ?? "");
    setPassword("");
    setPassphrase("");
    setCols(String(profile?.cols ?? 120));
    setRows(String(profile?.rows ?? 32));
    setVerifiedHost(profile?.trustFingerprintSha256
      ? { host: profile.host, port: profile.port, fingerprint: profile.trustFingerprintSha256 }
      : null);
    setValidationError(null);
  };

  const createProfileInput = (metadata: { id?: string; name: string }): ConnectionProfileInput | null => {
    const draft = readDraft();
    if (!draft) return null;
    return {
      ...metadata,
      kind: "ssh",
      environment: draft.environment,
      host: draft.host,
      port: draft.port,
      username: draft.username,
      authKind: draft.authKind,
      privateKeyPath: draft.privateKeyPath ?? null,
      trustFingerprintSha256: draft.trustFingerprintSha256 ?? null,
      cols: Number(cols),
      rows: Number(rows),
    };
  };

  const handleSubmit = (e: FormEvent) => {
    e.preventDefault();
    if (profileBusy) return;
    const draft = readDraft();
    if (draft) onSubmit(draft, profileId);
  };

  return (
    <div className="modal-backdrop" role="dialog" aria-modal="true" aria-labelledby="ssh-modal-title">
      <form className="modal-dialog" onSubmit={handleSubmit}>
        <h2 id="ssh-modal-title" className="modal-title">
          {t("sshModalTitle")}
        </h2>
        <ConnectionProfilePicker
          kind="ssh"
          createInput={createProfileInput}
          onSelect={selectProfile}
          onSaved={(profile) => setProfileId(profile.id)}
          onBusyChange={setProfileBusy}
        />

        {validationError && (
          <div className="state-card state-card-error" role="alert">
            <span>{validationError}</span>
          </div>
        )}

        <div className="form-grid">
          <div className="form-row-2col">
            <label className="field-group">
              <span className="field-label">{t("sshHostLabel")}</span>
              <input
                type="text"
                className="field-input"
                placeholder={t("sshHostPlaceholder")}
                value={host}
                onChange={(e) => setHost(e.target.value)}
                autoFocus
              />
            </label>
            <label className="field-group">
              <span className="field-label">{t("sshPortLabel")}</span>
              <input
                type="number"
                min={1}
                max={65535}
                className="field-input tabular-nums"
                value={port}
                onChange={(e) => setPort(e.target.value)}
              />
            </label>
          </div>

          <div className="form-row-2col">
            <label className="field-group">
              <span className="field-label">{t("sshUserLabel")}</span>
              <input
                type="text"
                className="field-input"
                placeholder={t("sshUserPlaceholder")}
                value={username}
                onChange={(e) => setUsername(e.target.value)}
              />
            </label>
            <label className="field-group">
              <span className="field-label">{t("sshEnvLabel")}</span>
              <select
                className="field-select"
                value={environment}
                onChange={(e) => setEnvironment(e.target.value as EnvironmentTag)}
              >
                <option value="local">{t("profileEnvironmentLocal")}</option>
                <option value="development">{t("sshEnvDevelopment")}</option>
                <option value="staging">{t("sshEnvStaging")}</option>
                <option value="production">{t("sshEnvProduction")}</option>
              </select>
            </label>
          </div>

          <label className="field-group">
            <span className="field-label">{t("sshAuthLabel")}</span>
            <select
              className="field-select"
              value={authKind}
              onChange={(e) => setAuthKind(e.target.value as "password" | "privateKey")}
            >
              <option value="password">{t("sshAuthPassword")}</option>
              <option value="privateKey">{t("sshAuthPrivateKey")}</option>
            </select>
          </label>

          {authKind === "password" ? (
            <label className="field-group">
              <span className="field-label">{t("sshPasswordLabel")}</span>
              <input
                type="password"
                className="field-input"
                value={password}
                onChange={(e) => setPassword(e.target.value)}
              />
            </label>
          ) : (
            <>
              <label className="field-group">
                <span className="field-label">{t("sshKeyPathLabel")}</span>
                <input
                  type="text"
                  className="field-input"
                  placeholder={t("sshKeyPathPlaceholder")}
                  value={privateKeyPath}
                  onChange={(e) => setPrivateKeyPath(e.target.value)}
                />
              </label>
              <label className="field-group">
                <span className="field-label">{t("sshPassphraseLabel")}</span>
                <input
                  type="password"
                  className="field-input"
                  value={passphrase}
                  onChange={(e) => setPassphrase(e.target.value)}
                />
              </label>
            </>
          )}
          <div className="form-row-2col">
            <label className="field-group">
              <span className="field-label">{t("sshColsLabel")}</span>
              <input type="number" min={1} max={65535} className="field-input tabular-nums" value={cols} onChange={(event) => setCols(event.target.value)} />
            </label>
            <label className="field-group">
              <span className="field-label">{t("sshRowsLabel")}</span>
              <input type="number" min={1} max={65535} className="field-input tabular-nums" value={rows} onChange={(event) => setRows(event.target.value)} />
            </label>
          </div>
        </div>

        <div className="modal-actions">
          <button type="button" className="btn btn-secondary" disabled={profileBusy} onClick={onCancel}>
            {t("cancel")}
          </button>
          {/* IRIS-UI-004: Single primary action in modal */}
          <button type="submit" className="btn btn-primary" disabled={profileBusy}>
            {t("sshConnectAction")}
          </button>
        </div>
      </form>
    </div>
  );
}
