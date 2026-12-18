import { FormEvent, useCallback, useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { useTranslation } from "react-i18next";
import type {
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
  onSubmit: (draft: SerialConnectionDraft) => void;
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

  const refreshPorts = useCallback(async () => {
    try {
      const list = await invoke<SerialPortInfo[]>("list_serial_ports");
      setPorts(list);
      if (list.length > 0) {
        setSelectedPort((prev) => prev || list[0].portName);
      }
    } catch {
      setPorts([]);
    }
  }, []);

  useEffect(() => {
    void refreshPorts();
  }, [refreshPorts]);

  const handleSubmit = (e: FormEvent) => {
    e.preventDefault();
    const portName = (manualPort.trim() || selectedPort.trim());
    if (!portName) {
      setValidationError(t("serialValidationRequired"));
      return;
    }
    setValidationError(null);
    onSubmit({
      portName,
      baudRate: Number(baudRate) || 115200,
      dataBits: Number(dataBits) || 8,
      parity,
      stopBits: Number(stopBits) || 1,
      flowControl,
      environment,
    });
  };

  return (
    <div className="modal-backdrop" role="dialog" aria-modal="true" aria-labelledby="serial-modal-title">
      <form className="modal-dialog" onSubmit={handleSubmit}>
        <div className="topbar">
          <h2 id="serial-modal-title" className="modal-title">
            {t("serialModalTitle")}
          </h2>
          <button type="button" className="btn btn-secondary" onClick={() => void refreshPorts()}>
            {t("serialRefreshPorts")}
          </button>
        </div>

        {validationError && (
          <div className="state-card state-card-error" role="alert">
            <span>{validationError}</span>
          </div>
        )}

        <div className="form-grid">
          {ports.length > 0 ? (
            <label className="field-group">
              <span className="field-label">{t("serialPortLabel")}</span>
              <select
                className="field-select"
                value={selectedPort}
                onChange={(e) => setSelectedPort(e.target.value)}
              >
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
              <option value="development">{t("sshEnvDevelopment")}</option>
              <option value="staging">{t("sshEnvStaging")}</option>
              <option value="production">{t("sshEnvProduction")}</option>
            </select>
          </label>
        </div>

        <div className="modal-actions">
          <button type="button" className="btn btn-secondary" onClick={onCancel}>
            {t("cancel")}
          </button>
          <button type="submit" className="btn btn-primary">
            {t("serialConnectAction")}
          </button>
        </div>
      </form>
    </div>
  );
}
