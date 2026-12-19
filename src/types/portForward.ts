export type ForwardKind = "local" | "remote" | "dynamic";

export interface ForwardConfig {
  kind: ForwardKind;
  bindAddress: string;
  bindPort: number;
  targetHost: string | null;
  targetPort: number | null;
}

export interface ForwardRule {
  id: string;
  config: ForwardConfig;
  status: "stopped" | "running" | "error";
  boundPort: number | null;
  lastError: string | null;
}
