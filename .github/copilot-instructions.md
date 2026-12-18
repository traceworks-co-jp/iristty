# GitHub Copilot Instructions — IrisTTY (OSS Core)

このリポジトリ（`traceworks-co-jp/iristty`）は、次世代ターミナル＆SSH/シリアルクライアント **IrisTTY** のパブリックOSSコア（Apache-2.0）です。コード生成・提案時は以下のルールを厳守してください。

## 1. リポジトリ境界と絶対禁止事項（Open-Core Separation）
- **Enterprise要素の混入禁止:** 有償版（`IrisTTY Enterprise` / `iristty-enterprise`）の名称、ライセンス検証・解除コード、MDM/GPOロックの強制ロジック、SIEMエクスポータ、特定PAMベンダー専用コネクタ、バイパス機構をこのリポジトリに含めないでください。
- **featureフラグ抱え込み禁止:** `#[cfg(feature = "enterprise")]` のような条件コンパイルで商用機能を同一コードベース内に同居させる設計は禁止です。
- **拡張フック契約の提供:** 外部拡張が必要な箇所（セッションライフサイクル、ログ書き込み、ガードレール評価、設定読み込み、配布マニフェスト読込、UIスロット）は、汎用的な Rust Trait / Tauri IPC / TypeScript Interface（拡張フック契約）として抽象化してください。
- **マルチルートワークスペース注意:** 隣接フォルダに `iristty-enterprise` が存在する場合でも、OSS側のコードから `iristty-enterprise` のファイルや型を参照・インポートしないでください。

## 2. 技術スタックと実装規約
- **Backend (Rust / Tauri v2):**
  - 非同期ランタイムは `tokio`、SSH/SFTPは `russh` / `russh-sftp`、PTYは `portable-pty`、シリアルは `tokio-serial`、文字コードは `encoding_rs`、エスケープ解析は `vte` を優先してください。
  - **高速ストリームIPC:** ターミナル入出力やシリアルストリーム等の高頻度データは、JSONシリアライズ遅延を避けるため `tauri::ipc::Channel` およびバイナリペイロードを使用してください。
  - **セキュリティ・メモリ保護:** パスワード・秘密鍵・パスフレーズ・トークンを扱う構造体には必ず `zeroize`（`Zeroize`, `ZeroizeOnDrop`）を適用し、秘密鍵の生データをフロントエンド（WebView）側へ渡さないでください。
  - **ゼロ・テレメトリ:** アナリティクス、自動クラッシュレポート、ユーザー意図のない外部通信処理を一切実装しないでください（エアギャップ環境での完全動作が前提）。
  - **ポータブル動作:** 実行ファイルと同階層に `portable_data/` が存在する場合は、レジストリや `%APPDATA%` を使わずそのディレクトリ内で設定・DB・ログを完結させてください。
- **Frontend (React 19 + TypeScript + Vite + Tailwind CSS):**
  - 状態管理は `Zustand`、多言語化は `react-i18next`（英語デフォルト＋自然な日本語、ハードコード文字列禁止）、ターミナル描画は `@xterm/xterm`（WebGL addon併用）を使用してください。

## 3. UI設計・デザインハーネス規約（AIスロップ排除）
実装前に必ず `DESIGN.md`、`design/tokens.json`、`design/rules.json`、`design/components/*.json` を確認してください。
- **色コード直書き禁止:** CSS / Tailwind / TSX 内での HEX (`#...`)、RGB、HSL、OKLCH の直書きや標準Tailwindカラーパレット（`bg-blue-500` 等）の直接使用を禁止します。必ず `tokens.json` から生成されたセマンティックCSS変数・トークンを参照してください。
- **4px基準スペーシングと階層:** 余白は限定トークン（`4, 8, 12, 16, 24, 32px`）のみを使用し、罫線（border）の多用ではなく余白（近接の原則）で情報を整理してください。
- **Primary操作の単一化:** 1つの画面領域・モーダルにつき Primary ボタンは1つのみとし、破壊的操作は主操作から離して確認ステップを設けてください。
- **6つの状態定義:** 主要パネル・一覧・フォームでは「初期・入力中・読み込み中・空（0件）・エラー・完了」の6状態を省略せず実装し、空状態とエラー状態には「理由」と「次の一手（再試行・フィルタ解除等）」を表示してください。
- **インタラクション:** `:hover`, `:active`, `:focus-visible`, `disabled` と非同期処理中の二重送信防止を明示し、数値・タイムスタンプ・バイト数には `tabular-nums` を適用してください。
- **コンテキスト表示:** 常時ボタンを並べず、接続種別（SSH時はSFTP、Serial時はHEX/DTR/プロッタ、NW時はDiff）に応じて優先UIを切り替えてください。

## 4. コーディング・テスト姿勢
- `unwrap()` / `expect()` の本番パスでの使用を避け、`thiserror` 等で型付けされたエラーを返し、UI側では「何が起き、どう対処すべきか」が分かる文言に変換してください。
- OS固有機能（WinRM/PSRP、Named Pipe、Windows状態Diff等）はターゲット分離（`#[cfg(target_os = "windows")]` やモジュール分離）を徹底し、macOS / Linux のクロスビルドを壊さないでください。