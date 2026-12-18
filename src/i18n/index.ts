import i18n from "i18next";
import { initReactI18next } from "react-i18next";

const resources = {
  en: {
    translation: {
      brand: "IrisTTY",
      envLocal: "LOCAL / PTY",
      highContrastOn: "High Contrast: ON",
      highContrastOff: "High Contrast: OFF",
      langToggle: "日本語",
      openLocalShell: "Open Local Shell",
      startingShell: "Starting Shell...",
      restartShell: "Restart Local Shell",
      confirmRestartPrompt: "Terminate active shell and restart?",
      confirmRestartAction: "Confirm Restart",
      cancel: "Cancel",
      sidebarHeading: "Active & Saved Hosts",
      sidebarAria: "Session Inventory",
      filterPlaceholder: "Filter hosts (Ctrl+K)...",
      stateInitial: "Local shell is closed.",
      stateLoading: "Initializing ConPTY stream...",
      stateEmpty: "No hosts match \"{{query}}\".",
      clearFilter: "Clear Filter",
      errorTitle: "Session Error",
      errorFallback: "Unexpected PTY failure.",
      retryConnection: "Retry Connection",
      localPowershell: "Local PowerShell",
      modePortable: "PORTABLE",
      modeStandard: "STANDARD",
      modeDetecting: "Mode: Detecting...",
      modeFormat: "Mode: {{mode}} ({{dir}})",
      statusMetrics: "TTY {{cols}}x{{rows}} | v{{version}}",
    },
  },
  ja: {
    translation: {
      brand: "IrisTTY",
      envLocal: "ローカル / PTY",
      highContrastOn: "ハイコントラスト: ON",
      highContrastOff: "ハイコントラスト: OFF",
      langToggle: "EN",
      openLocalShell: "ローカルシェルを開く",
      startingShell: "シェル起動中...",
      restartShell: "ローカルシェルを再起動",
      confirmRestartPrompt: "実行中のシェルを終了して再起動しますか？",
      confirmRestartAction: "再起動を実行",
      cancel: "キャンセル",
      sidebarHeading: "接続中・保存済みホスト",
      sidebarAria: "セッション一覧",
      filterPlaceholder: "ホストを絞り込み (Ctrl+K)...",
      stateInitial: "ローカルシェルは終了しています。",
      stateLoading: "ConPTY ストリームを初期化しています...",
      stateEmpty: "「{{query}}」に一致するホストはありません。",
      clearFilter: "フィルタを解除",
      errorTitle: "セッションエラー",
      errorFallback: "予期しない PTY エラーが発生しました。",
      retryConnection: "再試行",
      localPowershell: "ローカル PowerShell",
      modePortable: "ポータブル",
      modeStandard: "標準",
      modeDetecting: "モード判定中...",
      modeFormat: "モード: {{mode}} ({{dir}})",
      statusMetrics: "TTY {{cols}}x{{rows}} | v{{version}}",
    },
  },
};

const initialLang =
  typeof navigator !== "undefined" && navigator.language.toLowerCase().startsWith("ja")
    ? "ja"
    : "en";

void i18n.use(initReactI18next).init({
  resources,
  lng: initialLang,
  fallbackLng: "en",
  interpolation: {
    escapeValue: false,
  },
});

export default i18n;
