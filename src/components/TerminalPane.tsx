import { useEffect, useRef } from "react";
import { Channel, invoke } from "@tauri-apps/api/core";
import { Terminal } from "@xterm/xterm";
import { FitAddon } from "@xterm/addon-fit";
import { WebglAddon } from "@xterm/addon-webgl";
import "@xterm/xterm/css/xterm.css";

interface TerminalPaneProps {
  onSessionReady: (sessionId: string, cols: number, rows: number) => void;
  onSessionError: (message: string) => void;
}

export function TerminalPane({ onSessionReady, onSessionError }: TerminalPaneProps) {
  const containerRef = useRef<HTMLDivElement | null>(null);

  useEffect(() => {
    const el = containerRef.current;
    if (!el) return;

    const styles = getComputedStyle(document.documentElement);
    const bg = styles.getPropertyValue("--iris-surface-terminal").trim();
    const fg = styles.getPropertyValue("--iris-text-primary").trim();
    const cursor = styles.getPropertyValue("--iris-accent-primary").trim();

    const term = new Terminal({
      cursorBlink: true,
      fontSize: 13,
      fontFamily: styles.getPropertyValue("--iris-font-mono").trim() || "monospace",
      theme: {
        background: bg,
        foreground: fg,
        cursor: cursor,
      },
    });

    const fitAddon = new FitAddon();
    term.loadAddon(fitAddon);
    term.open(el);

    try {
      const webgl = new WebglAddon();
      webgl.onContextLoss(() => webgl.dispose());
      term.loadAddon(webgl);
    } catch {
      // Fallback to standard renderer when WebGL2 is unavailable
    }

    fitAddon.fit();

    let activeSessionId: string | null = null;
    let disposed = false;
    const encoder = new TextEncoder();

    const outputChannel = new Channel<number[]>();
    outputChannel.onmessage = (chunk) => {
      if (!disposed) {
        term.write(new Uint8Array(chunk));
      }
    };

    invoke<string>("spawn_local_session", {
      cols: term.cols,
      rows: term.rows,
      onOutput: outputChannel,
    })
      .then((id) => {
        if (disposed) {
          void invoke("close_session", { sessionId: id });
          return;
        }
        activeSessionId = id;
        onSessionReady(id, term.cols, term.rows);
      })
      .catch((err: unknown) => {
        onSessionError(String(err));
      });

    const dataSub = term.onData((data) => {
      if (!activeSessionId) return;
      const bytes = Array.from(encoder.encode(data));
      void invoke("write_session_input", {
        sessionId: activeSessionId,
        data: bytes,
      }).catch((err: unknown) => {
        onSessionError(String(err));
      });
    });

    const observer = new ResizeObserver(() => {
      fitAddon.fit();
      if (activeSessionId) {
        void invoke("resize_session", {
          sessionId: activeSessionId,
          cols: term.cols,
          rows: term.rows,
        });
        onSessionReady(activeSessionId, term.cols, term.rows);
      }
    });
    observer.observe(el);

    return () => {
      disposed = true;
      observer.disconnect();
      dataSub.dispose();
      if (activeSessionId) {
        void invoke("close_session", { sessionId: activeSessionId });
      }
      term.dispose();
    };
  }, [onSessionError, onSessionReady]);

  return <div ref={containerRef} className="terminal-host" />;
}
