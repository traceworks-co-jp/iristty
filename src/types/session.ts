export type EnvironmentTag = "local" | "development" | "staging" | "production";

export type SerialParity = "none" | "odd" | "even";
export type SerialFlowControl = "none" | "software" | "hardware";

export interface SshConnectionDraft {
  host: string;
  port: number;
  username: string;
  authKind: "password" | "privateKey";
  password?: string;
  privateKeyPath?: string;
  passphrase?: string;
  environment: EnvironmentTag;
  trustFingerprintSha256?: string;
}

export interface SerialConnectionDraft {
  portName: string;
  baudRate: number;
  dataBits: number;
  parity: SerialParity;
  stopBits: number;
  flowControl: SerialFlowControl;
  environment: EnvironmentTag;
}

export type SessionTarget =
  | { kind: "local" }
  | { kind: "ssh"; config: SshConnectionDraft }
  | { kind: "serial"; config: SerialConnectionDraft };

export interface PendingHostKeyPrompt {
  hostPort: string;
  algorithm: string;
  fingerprintSha256: string;
}

export interface TabDescriptor {
  tabId: string;
  title: string;
  environment: EnvironmentTag;
  target: SessionTarget;
  backendSessionId: string | null;
  status: "connecting" | "ready" | "closed" | "error";
  errorMessage: string | null;
  pendingHostKey: PendingHostKeyPrompt | null;
  cols: number;
  rows: number;
}
