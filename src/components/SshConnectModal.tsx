import { FormEvent, useState } from "react";
import { useTranslation } from "react-i18next";
import type { EnvironmentTag, SshConnectionDraft } from "../types/session";

interface SshConnectModalProps {
  onSubmit: (draft: SshConnectionDraft) => void;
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

  const handleSubmit = (e: FormEvent) => {
    e.preventDefault();
    const parsedPort = Number(port);
    if (!host.trim() || !username.trim() || !Number.isInteger(parsedPort) || parsedPort < 1 || parsedPort > 65535) {
      setValidationError(t("sshValidationRequired"));
      return;
    }
    if (authKind === "privateKey" && !privateKeyPath.trim()) {
      setValidationError(t("sshValidationKeyRequired"));
      return;
    }

    setValidationError(null);
    onSubmit({
      host: host.trim(),
      port: parsedPort,
      username: username.trim(),
      authKind,
      password: authKind === "password" ? password : undefined,
      privateKeyPath: authKind === "privateKey" ? privateKeyPath.trim() : undefined,
      passphrase: authKind === "privateKey" && passphrase ? passphrase : undefined,
      environment,
    });
  };

  return (
    <div className="modal-backdrop" role="dialog" aria-modal="true" aria-labelledby="ssh-modal-title">
      <form className="modal-dialog" onSubmit={handleSubmit}>
        <h2 id="ssh-modal-title" className="modal-title">
          {t("sshModalTitle")}
        </h2>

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
        </div>

        <div className="modal-actions">
          <button type="button" className="btn btn-secondary" onClick={onCancel}>
            {t("cancel")}
          </button>
          {/* IRIS-UI-004: Single primary action in modal */}
          <button type="submit" className="btn btn-primary">
            {t("sshConnectAction")}
          </button>
        </div>
      </form>
    </div>
  );
}
