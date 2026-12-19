import { FormEvent, useCallback, useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { useTranslation } from "react-i18next";
import { ConnectionProfilePicker } from "./ConnectionProfilePicker";
import type {
  ConnectionProfile,
  ConnectionProfileInput,
  EnvironmentTag,
  SerialConnectionDraft,
  SerialFlowControl,
  SerialParity,
} from "../types/session";

interface SerialPortInfo {
  portName: string;
  portType: string;
  manufacturer?: string | null;
  product?: string | null;
}

interface SerialConnectModalProps {
  onSubmit: (draft: SerialConnectionDraft, profileId?: string) => void;
  onCancel: () => void;
}

const BAUD_RATES = [9600, 19200, 38400, 57600, 115200, 230400, 460800, 921600];

export function SerialConnectModal({ onSubmit, onCancel }: SerialConnectModalProps) {
  const { t } = useTranslation();
  const [ports, setPorts] = useState<SerialPortInfo[]>([]);
  const [selectedPort, setSelectedPort] = useState("");
  const [manualPort, setManualPort] = useState("");
  const [baudRate, setBaudRate] = useState("115200");
  const [dataBits, setDataBits] = useState("8");
  const [parity, setParity] = useState<SerialParity>("none");
  const [stopBits, setStopBits] = useState("1");
  const [flowControl, setFlowControl] = useState<SerialFlowControl>("none");
  const [environment, setEnvironment] = useState<EnvironmentTag>("development");
  const [validationError, setValidationError] = useState<string | null>(null);
  const [profileId, setProfileId] = useState<string | undefined>();
  const [profileBusy, setProfileBusy] = useState(true);
  const [portsLoading, setPortsLoading] = useState(false);
  const [portsError, setPortsError] = useState<string | null>(null);

  const refreshPorts = useCallback(async () => {
    setPortsLoading(true);
    setPortsError(null);
    try {
      const list = await invoke<SerialPortInfo[]>("list_serial_ports");
      setPorts(list);
      if (list.length > 0) {
        setSelectedPort((prev) => prev || list[0].portName);
      }
    } catch (err: unknown) {
      setPortsError(String(err));
    } finally {
      setPortsLoading(false);
    }
  }, []);

  useEffect(() => {
    void refreshPorts();
  }, [refreshPorts]);

  const readDraft = (): SerialConnectionDraft | null => {
    const portName = (manualPort.trim() || selectedPort.trim());
    if (!portName) {
      setValidationError(t("serialValidationRequired"));
      return null;
    }
    const parsedBaud = Number(baudRate);
    if (!Number.isInteger(parsedBaud) || parsedBaud < 1 || parsedBaud > 4294967295) {
      setValidationError(t("serialValidationBaud"));
      return null;
    }
    setValidationError(null);
    return {
      portName,
      baudRate: parsedBaud,
      dataBits: Number(dataBits),
      parity,
      stopBits: Number(stopBits),
      flowControl,
      environment,
    };
  };

  const selectProfile = (profile: ConnectionProfile | null) => {
    if (profile && profile.kind !== "serial") return;
    setProfileId(profile?.id);
    setSelectedPort(profile?.portName ?? ports[0]?.portName ?? "");
    setManualPort("");
    setBaudRate(String(profile?.baudRate ?? 115200));
    setDataBits(String(profile?.dataBits ?? 8));
    setParity(profile?.parity ?? "none");
    setStopBits(String(profile?.stopBits ?? 1));
    setFlowControl(profile?.flowControl ?? "none");
    setEnvironment(profile?.environment ?? "development");
    setValidationError(null);
  };

  const createProfileInput = (metadata: { id?: string; name: string }): ConnectionProfileInput | null => {
    const draft = readDraft();
    if (!draft) return null;
    return { ...metadata, ...draft, kind: "serial" };
  };

  const handleSubmit = (e: FormEvent) => {
    e.preventDefault();
    if (profileBusy || portsLoading) return;
    const draft = readDraft();
    if (draft) onSubmit(draft, profileId);
  };

  return (
    <div className="modal-backdrop" role="dialog" aria-modal="true" aria-labelledby="serial-modal-title">
      <form className="modal-dialog" onSubmit={handleSubmit}>
        <div className="topbar">
          <h2 id="serial-modal-title" className="modal-title">
            {t("serialModalTitle")}
          </h2>
          <button type="button" className="btn btn-secondary" disabled={portsLoading || profileBusy} onClick={() => void refreshPorts()}>
            {t("serialRefreshPorts")}
          </button>
        </div>
        <ConnectionProfilePicker
          kind="serial"
          createInput={createProfileInput}
          onSelect={selectProfile}
          onSaved={(profile) => setProfileId(profile.id)}
          onBusyChange={setProfileBusy}
        />
        {portsError && (
          <div className="state-card state-card-error" role="alert">
            <span>{t("serialPortsFailed", { error: portsError })}</span>
          </div>
        )}

        {validationError && (
          <div className="state-card state-card-error" role="alert">
            <span>{validationError}</span>
          </div>
        )}

        <div className="form-grid">
          {(ports.length > 0 || selectedPort) ? (
            <label className="field-group">
              <span className="field-label">{t("serialPortLabel")}</span>
              <select
                className="field-select"
                value={selectedPort}
                disabled={portsLoading}
                onChange={(e) => {
                  setSelectedPort(e.target.value);
                  setManualPort("");
                }}
              >
                {selectedPort && !ports.some((port) => port.portName === selectedPort) && (
                  <option value={selectedPort}>{t("serialPortUnavailable", { port: selectedPort })}</option>
                )}
                {ports.map((p) => (
                  <option key={p.portName} value={p.portName}>
                    {p.portName} ({p.portType}
                    {p.product ? ` - ${p.product}` : ""})
                  </option>
                ))}
              </select>
            </label>
          ) : (
            <div className="state-card">
              <span>{t("serialNoPorts")}</span>
            </div>
          )}
          {selectedPort && !portsLoading && !ports.some((port) => port.portName === selectedPort) && (
            <div className="state-card">
              <span>{t("serialProfilePortMissing", { port: selectedPort })}</span>
            </div>
          )}

          <div className="form-row-2col">
            <label className="field-group">
              <span className="field-label">{t("serialManualPortLabel")}</span>
              <input
                type="text"
                className="field-input"
                placeholder="COM3 / /dev/ttyUSB0"
                value={manualPort}
                onChange={(e) => setManualPort(e.target.value)}
              />
            </label>
            <label className="field-group">
              <span className="field-label">{t("serialBaudLabel")}</span>
              <select
                className="field-select tabular-nums"
                value={baudRate}
                onChange={(e) => setBaudRate(e.target.value)}
              >
                {!BAUD_RATES.includes(Number(baudRate)) && <option value={baudRate}>{baudRate}</option>}
                {BAUD_RATES.map((b) => (
                  <option key={b} value={b}>
                    {b}
                  </option>
                ))}
              </select>
            </label>
          </div>

          <div className="form-row-2col">
            <label className="field-group">
              <span className="field-label">{t("serialParityLabel")}</span>
              <select
                className="field-select"
                value={parity}
                onChange={(e) => setParity(e.target.value as SerialParity)}
              >
                <option value="none">None</option>
                <option value="even">Even</option>
                <option value="odd">Odd</option>
              </select>
            </label>
            <label className="field-group">
              <span className="field-label">{t("serialFlowLabel")}</span>
              <select
                className="field-select"
                value={flowControl}
                onChange={(e) => setFlowControl(e.target.value as SerialFlowControl)}
              >
                <option value="none">None</option>
                <option value="software">XON/XOFF</option>
                <option value="hardware">RTS/CTS</option>
              </select>
            </label>
          </div>

          <div className="form-row-2col">
            <label className="field-group">
              <span className="field-label">{t("serialDataBitsLabel")}</span>
              <select
                className="field-select tabular-nums"
                value={dataBits}
                onChange={(e) => setDataBits(e.target.value)}
              >
                <option value="8">8</option>
                <option value="7">7</option>
                <option value="6">6</option>
                <option value="5">5</option>
              </select>
            </label>
            <label className="field-group">
              <span className="field-label">{t("serialStopBitsLabel")}</span>
              <select
                className="field-select tabular-nums"
                value={stopBits}
                onChange={(e) => setStopBits(e.target.value)}
              >
                <option value="1">1</option>
                <option value="2">2</option>
              </select>
            </label>
          </div>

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

        <div className="modal-actions">
          <button type="button" className="btn btn-secondary" disabled={profileBusy} onClick={onCancel}>
            {t("cancel")}
          </button>
          <button type="submit" className="btn btn-primary" disabled={profileBusy || portsLoading}>
            {t("serialConnectAction")}
          </button>
        </div>
      </form>
    </div>
  );
}
