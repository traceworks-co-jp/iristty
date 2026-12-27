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
  cols?: number;
  rows?: number;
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
  hexMode: boolean;
  status: "connecting" | "ready" | "closed" | "error";
  errorMessage: string | null;
  pendingHostKey: PendingHostKeyPrompt | null;
  cols: number;
  rows: number;
  profileId?: string;
}

export type ConnectionProfileSettings =
  | {
      kind: "ssh";
      host: string;
      port: number;
      username: string;
      authKind: SshConnectionDraft["authKind"];
      privateKeyPath: string | null;
      trustFingerprintSha256: string | null;
      cols: number;
      rows: number;
    }
  | {
      kind: "serial";
      portName: string;
      baudRate: number;
      dataBits: number;
      parity: SerialParity;
      stopBits: number;
      flowControl: SerialFlowControl;
    };

export type ConnectionProfile = ConnectionProfileSettings & {
  id: string;
  name: string;
  environment: EnvironmentTag;
  createdAtMs: number;
  updatedAtMs: number;
  lastUsedAtMs: number | null;
};

// Explicit settings only: never spread an SSH draft containing credentials into this input.
export type ConnectionProfileInput = ConnectionProfileSettings & {
  id?: string;
  name: string;
  environment: EnvironmentTag;
};

export interface ConnectionProfilesDocument {
  schemaVersion: 1;
  profiles: ConnectionProfile[];
}
