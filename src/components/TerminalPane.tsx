import { memo, useEffect, useRef, useState } from "react";
import { Channel, invoke } from "@tauri-apps/api/core";
import { Terminal } from "@xterm/xterm";
import { FitAddon } from "@xterm/addon-fit";
import { WebglAddon } from "@xterm/addon-webgl";
import { useTranslation } from "react-i18next";
import "@xterm/xterm/css/xterm.css";
import type { PendingHostKeyPrompt, SessionTarget } from "../types/session";
import type { InputOutcome, InputResolution, InputReview } from "../types/guardrail";
import { GuardrailModal } from "./GuardrailModal";
import { allowTerminalKeyEvent, readTerminalClipboard } from "./terminalClipboard";
import type { ClipboardReadFailure } from "./terminalClipboard";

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

// Keep in sync with iristty_core::guardrail::terminal_report; never classify paste as a report.
function isTerminalReport(data: string): boolean {
  const match = /^\u001b\[(?:I|O|0n|\??[0-9]+;[0-9]+R|[?>][0-9]+(?:;[0-9]+)*c|[468];[0-9]+;[0-9]+t|\??[0-9]+;[0-9]+\$y)$/.exec(data);
  return match?.[0] === data;
}

export const TerminalPane = memo(function TerminalPane({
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
  const { t } = useTranslation();
  const containerRef = useRef<HTMLDivElement | null>(null);
  const termRef = useRef<Terminal | null>(null);
  const fitRef = useRef<FitAddon | null>(null);
  const webglRef = useRef<WebglAddon | null>(null);
  const hexModeRef = useRef<boolean>(hexMode);
  const [inputReview, setInputReview] = useState<InputReview | null>(null);
  const [inputError, setInputError] = useState<string | ClipboardReadFailure | null>(null);
  const resolveInputRef = useRef<((resolution: InputResolution) => Promise<void>) | null>(null);
  const activeRef = useRef(isActive);
  const inputBlockedRef = useRef(false);

  useEffect(() => {
    hexModeRef.current = hexMode;
  }, [hexMode]);

  useEffect(() => {
    const el = containerRef.current;
    if (!el) return;
    setInputReview(null);
    setInputError(null);
    inputBlockedRef.current = false;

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
    let inputPaused = false;
    let pendingReview: InputReview | null = null;
    let inputQueue = Promise.resolve();
    let inputGeneration = 0;
    let resolvingInput = false;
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
      pendingReview = null;
      if (!disposed) {
        setInputReview(null);
        setInputError(null);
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

    const sendInput = (data: string, paste = false) => {
      const report = !paste && isTerminalReport(data);
      if (!data || !activeSessionId || closingRequested || (!report && (inputPaused || resolvingInput))) return;
      const generation = inputGeneration;
      const bracketed = paste && term.modes.bracketedPasteMode;
      inputQueue = inputQueue.then(async () => {
        if (!activeSessionId || closingRequested || disposed ||
          (!report && (inputPaused || resolvingInput || generation !== inputGeneration))) return;
        const outcome = await invoke<InputOutcome>("write_session_input", encoder.encode(data), {
          headers: {
            "x-session-id": activeSessionId,
            "x-input-source": report ? "terminalReport" : paste ? "paste" : "keyboard",
            "x-bracketed-paste": String(bracketed),
          },
        });
        if (disposed || closingRequested || closedByBackend) return;
        if (!report && generation !== inputGeneration) return;
        if (outcome.kind === "review") {
          if (report) throw new Error("terminal report unexpectedly requires input review");
          inputGeneration += 1;
          inputPaused = true;
          inputBlockedRef.current = true;
          pendingReview = outcome.review;
          setInputReview(outcome.review);
        }
      }).catch((err: unknown) => {
        if (disposed || closingRequested || closedByBackend) return;
        if (report) {
          onSessionError(tabId, String(err));
          return;
        }
        if (generation !== inputGeneration) return;
        inputGeneration += 1;
        inputPaused = true;
        inputBlockedRef.current = true;
        setInputError(String(err));
      });
    };
    resolveInputRef.current = async (resolution) => {
      if (resolvingInput) throw new Error("an input decision is already in progress");
      resolvingInput = true;
      inputPaused = true;
      inputBlockedRef.current = true;
      inputGeneration += 1;
      try {
        if (pendingReview && activeSessionId && !closedByBackend && !closingRequested) {
          await invoke("resolve_session_input", {
            sessionId: activeSessionId,
            reviewId: pendingReview.id,
            ...resolution,
          });
        } else if (!resolution.cancel) {
          throw new Error("session is no longer available");
        }
        if (disposed) return;
        pendingReview = null;
        setInputReview(null);
        setInputError(null);
        if (activeRef.current) term.focus();
        inputPaused = false;
        inputBlockedRef.current = false;
      } finally {
        resolvingInput = false;
      }
    };
    const pasteInput = (event: ClipboardEvent) => {
      event.preventDefault();
      event.stopImmediatePropagation();
      if (!activeSessionId || closingRequested || disposed || inputPaused || resolvingInput) return;
      const clipboard = readTerminalClipboard(event.clipboardData);
      if (!clipboard.ok) {
        const generation = inputGeneration;
        inputQueue = inputQueue.then(() => {
          if (!activeSessionId || closingRequested || disposed || inputPaused || resolvingInput ||
            generation !== inputGeneration) return;
          inputGeneration += 1;
          inputPaused = true;
          inputBlockedRef.current = true;
          setInputError(clipboard.error);
        });
        return;
      }
      sendInput(clipboard.text, true);
    };
    // Let the browser provide clipboard text instead of forwarding Ctrl+V to the shell.
    term.attachCustomKeyEventHandler(allowTerminalKeyEvent);
    el.addEventListener("paste", pasteInput, true);
    const dataSub = term.onData((data) => {
      sendInput(data);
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
      el.removeEventListener("paste", pasteInput, true);
      resolveInputRef.current = null;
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
    activeRef.current = isActive;
    if (isActive && fitRef.current && termRef.current) {
      fitRef.current.fit();
      if (!inputBlockedRef.current) termRef.current.focus();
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

  return <>
    <div ref={containerRef} className="terminal-host" />
    {isActive && (inputReview || inputError) && <GuardrailModal
      key={inputReview?.id ?? "input-error"}
      review={inputReview}
      inputError={inputError !== null && typeof inputError === "object"
        ? t(`guardrailClipboard_${inputError.reason}`, { error: inputError.detail })
        : inputError}
      onResolve={async (resolution) => {
        const resolve = resolveInputRef.current;
        if (!resolve) throw new Error("session is no longer available");
        await resolve(resolution);
      }}
    />}
  </>;
});
