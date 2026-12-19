import { useEffect, useRef } from "react";
import { Channel, invoke } from "@tauri-apps/api/core";
import { Terminal } from "@xterm/xterm";
import { FitAddon } from "@xterm/addon-fit";
import { WebglAddon } from "@xterm/addon-webgl";
import "@xterm/xterm/css/xterm.css";
import type { PendingHostKeyPrompt, SessionTarget } from "../types/session";

interface SessionClosedEvent {
  sessionId: string;
  reason?: string | null;
}

type SshSpawnOutcome =
  | { kind: "connected"; sessionId: string }
  | {
      kind: "hostKeyVerificationRequired";
      hostPort: string;
      algorithm: string;
      fingerprintSha256: string;
    };

interface TerminalPaneProps {
  tabId: string;
  isActive: boolean;
  hexMode: boolean;
  target: SessionTarget;
  theme: "dark" | "high-contrast-dark";
  onSessionStarting: (tabId: string, close: () => Promise<void>) => void;
  onSessionReady: (tabId: string, sessionId: string, cols: number, rows: number) => void;
  onHostKeyRequired: (tabId: string, prompt: PendingHostKeyPrompt) => void;
  onDimensionsChange: (tabId: string, cols: number, rows: number) => void;
  onSessionClosed: (tabId: string, reason?: string | null) => void;
  onSessionError: (tabId: string, message: string) => void;
}

function readTerminalThemeFromTokens() {
  const styles = getComputedStyle(document.documentElement);
  return {
    background: styles.getPropertyValue("--iris-surface-terminal").trim(),
    foreground: styles.getPropertyValue("--iris-text-primary").trim(),
    cursor: styles.getPropertyValue("--iris-accent-primary").trim(),
    fontFamily: styles.getPropertyValue("--iris-font-mono").trim() || "monospace",
  };
}

function attachWebglRenderer(term: Terminal, slot: { current: WebglAddon | null }) {
  slot.current?.dispose();
  slot.current = null;
  try {
    const webgl = new WebglAddon();
    webgl.onContextLoss(() => {
      webgl.dispose();
      if (slot.current === webgl) {
        slot.current = null;
      }
    });
    term.loadAddon(webgl);
    slot.current = webgl;
  } catch {
    // Fallback to standard renderer when WebGL2 is unavailable
  }
}

function formatHexDump(bytes: Uint8Array): string {
  const chunks: string[] = [];
  for (let i = 0; i < bytes.length; i += 16) {
    const slice = bytes.subarray(i, Math.min(i + 16, bytes.length));
    const hex = Array.from(slice)
      .map((b) => b.toString(16).padStart(2, "0").toUpperCase())
      .join(" ");
    const ascii = Array.from(slice)
      .map((b) => (b >= 0x20 && b <= 0x7e ? String.fromCharCode(b) : "."))
      .join("");
    const offset = i.toString(16).padStart(8, "0").toUpperCase();
    chunks.push(`${offset}  ${hex.padEnd(47, " ")}  |${ascii}|`);
  }
  return chunks.join("\r\n") + "\r\n";
}

export function TerminalPane({
  tabId,
  isActive,
  hexMode,
  target,
  theme,
  onSessionStarting,
  onSessionReady,
  onHostKeyRequired,
  onDimensionsChange,
  onSessionClosed,
  onSessionError,
}: TerminalPaneProps) {
  const containerRef = useRef<HTMLDivElement | null>(null);
  const termRef = useRef<Terminal | null>(null);
  const fitRef = useRef<FitAddon | null>(null);
  const webglRef = useRef<WebglAddon | null>(null);
  const hexModeRef = useRef<boolean>(hexMode);

  useEffect(() => {
    hexModeRef.current = hexMode;
  }, [hexMode]);

  useEffect(() => {
    const el = containerRef.current;
    if (!el) return;

    const tokenTheme = readTerminalThemeFromTokens();
    const term = new Terminal({
      ...(target.kind === "ssh" ? { cols: target.config.cols ?? 120, rows: target.config.rows ?? 32 } : {}),
      screenReaderMode: true,
      cursorBlink: true,
      fontSize: 13,
      fontFamily: tokenTheme.fontFamily,
      theme: {
        background: tokenTheme.background,
        foreground: tokenTheme.foreground,
        cursor: tokenTheme.cursor,
      },
    });
    termRef.current = term;

    const fitAddon = new FitAddon();
    fitRef.current = fitAddon;
    term.loadAddon(fitAddon);
    term.open(el);
    attachWebglRenderer(term, webglRef);
    if (el.clientWidth > 0 && el.clientHeight > 0) {
      fitAddon.fit();
    }

    let activeSessionId: string | null = null;
    let closedByBackend = false;
    let closingRequested = false;
    let disposed = false;
    const encoder = new TextEncoder();

    const outputChannel = new Channel<ArrayBuffer | Uint8Array | number[]>();
    outputChannel.onmessage = (chunk) => {
      if (disposed) return;
      const bytes =
        chunk instanceof ArrayBuffer
          ? new Uint8Array(chunk)
          : chunk instanceof Uint8Array
            ? chunk
            : new Uint8Array(chunk);
      if (hexModeRef.current) {
        term.write(formatHexDump(bytes));
      } else {
        term.write(bytes);
      }
    };

    const closedChannel = new Channel<SessionClosedEvent>();
    closedChannel.onmessage = (evt) => {
      closedByBackend = true;
      activeSessionId = null;
      if (!disposed) {
        onSessionClosed(tabId, evt.reason);
      }
    };

    const cols = Math.max(40, term.cols || 120);
    const rows = Math.max(12, term.rows || 32);

    const spawnSession = async (): Promise<SshSpawnOutcome | { kind: "failed" }> => {
      try {
        if (target.kind === "ssh") {
          const cfg = target.config;
          return await invoke<SshSpawnOutcome>("spawn_ssh_session", {
            payload: {
              host: cfg.host,
              port: cfg.port,
              username: cfg.username,
              authKind: cfg.authKind,
              password: cfg.password ?? null,
              privateKeyPath: cfg.privateKeyPath ?? null,
              passphrase: cfg.passphrase ?? null,
              environment: cfg.environment,
              cols,
              rows,
              trustFingerprintSha256: cfg.trustFingerprintSha256 ?? null,
            },
            onOutput: outputChannel,
            onClosed: closedChannel,
          });
        }
        const sessionId = await invoke<string>(
          target.kind === "serial" ? "spawn_serial_session" : "spawn_local_session",
          {
            ...(target.kind === "serial"
              ? { payload: target.config }
              : { cols, rows }),
            onOutput: outputChannel,
            onClosed: closedChannel,
          }
        );
        return { kind: "connected", sessionId };
      } catch (err: unknown) {
        if (!disposed) {
          onSessionError(tabId, String(err));
        }
        return { kind: "failed" };
      }
    };

    const spawnedSession = spawnSession();
    let closePromise: Promise<void> | null = null;
    let closeFailed = false;
    const closeSession = (retry = false): Promise<void> => {
      closingRequested = true;
      if (retry && closeFailed) {
        closePromise = null;
        closeFailed = false;
      }
      if (!closePromise) {
        closePromise = spawnedSession
          .then(async (outcome) => {
            if (outcome.kind === "connected") {
              await invoke("close_session", { sessionId: outcome.sessionId });
            }
          })
          .catch((err: unknown) => {
            closeFailed = true;
            throw err;
          });
      }
      return closePromise;
    };
    const reportCloseError = (err: unknown) => {
      void invoke("record_frontend_error", {
        source: "terminal_cleanup",
        message: String(err),
        sessionId: activeSessionId,
      }).catch((reportError: unknown) => console.error(reportError));
    };
    onSessionStarting(tabId, () => closeSession(true));

    void spawnedSession.then((outcome) => {
      if (disposed) {
        void closeSession().catch(reportCloseError);
        return;
      }
      if (outcome.kind === "connected") {
        if (closedByBackend || closingRequested) return;
        activeSessionId = outcome.sessionId;
        onSessionReady(tabId, outcome.sessionId, cols, rows);
      } else if (outcome.kind === "hostKeyVerificationRequired") {
        onHostKeyRequired(tabId, {
          hostPort: outcome.hostPort,
          algorithm: outcome.algorithm,
          fingerprintSha256: outcome.fingerprintSha256,
        });
      }
    });

    const dataSub = term.onData((data) => {
      if (!activeSessionId || closingRequested) return;
      const rawBytes = encoder.encode(data);
      void invoke("write_session_input", rawBytes, {
        headers: { "x-session-id": activeSessionId },
      }).catch((err: unknown) => {
        if (!disposed) {
          onSessionError(tabId, String(err));
        }
      });
    });

    const observer = new ResizeObserver(() => {
      if (!el.clientWidth || !el.clientHeight) return;
      fitAddon.fit();
      onDimensionsChange(tabId, term.cols, term.rows);
      if (activeSessionId) {
        void invoke("resize_session", {
          sessionId: activeSessionId,
          cols: term.cols,
          rows: term.rows,
        });
      }
    });
    observer.observe(el);

    return () => {
      disposed = true;
      observer.disconnect();
      dataSub.dispose();
      webglRef.current?.dispose();
      webglRef.current = null;
      fitRef.current = null;
      termRef.current = null;
      if (!closedByBackend) {
        void closeSession().catch(reportCloseError);
      }
      term.dispose();
    };
  }, [
    onDimensionsChange,
    onHostKeyRequired,
    onSessionClosed,
    onSessionError,
    onSessionReady,
    onSessionStarting,
    tabId,
    target,
  ]);

  useEffect(() => {
    if (isActive && fitRef.current && termRef.current) {
      fitRef.current.fit();
      termRef.current.focus();
    }
  }, [isActive]);

  useEffect(() => {
    document.documentElement.setAttribute("data-theme", theme);
    const term = termRef.current;
    if (!term) return;

    const next = readTerminalThemeFromTokens();
    term.options.theme = {
      background: next.background,
      foreground: next.foreground,
      cursor: next.cursor,
    };
    if (webglRef.current) {
      attachWebglRenderer(term, webglRef);
    }
    term.refresh(0, Math.max(0, term.rows - 1));
  }, [theme]);

  return <div ref={containerRef} className="terminal-host" />;
}
