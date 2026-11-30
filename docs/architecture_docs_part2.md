## Part 2 / 4：宣言的UIフレームワーク・コアランタイム・マルチコア並列制御

---

## 5. 宣言的UIフレームワークと `#[ui_component]` コンパイル設計

本OS上のアプリケーションは、命令的なUI操作やイベントハンドラを排除し、4つの宣言的プリミティブによって記述される。単一のソースコードから「人間向けのGPU描画」と「AI向けのMCPインターフェース」をコンパイル時に同時生成（Multi-Target Codegen）する。

### 5.1 4つの宣言的プリミティブ

1. **`State`（不変データ構造）：** 永続データ構造（`imbl::HashMap`, `imbl::Vector`, `Arc<T>`）で構成され、クローンや分岐（フォーク）が構造共有により $O(1)$ で完了する。
2. **`Computed`（派生状態）：** `State` から純粋関数で導出される読み取り専用値。依存グラフ（DAG）に基づきマルチコアで並列再計算される。
3. **`Transition`（純粋状態遷移）：** 入力（`Action`）を受け取り新しい `State` を返す決定論的な純粋関数。非同期処理や外部I/Oを一切持たない。
4. **`Effect`（隔離された副作用）：** 外部通信や永続ストレージ書き込みを行う非同期処理。必ず `#[side_effect(...)]` と実行前提条件 `#[guard(...)]` を持つ。

### 5.2 Procedural Macro（`#[ui_component]`）の4段階コンパイルパイプライン

```text
[ 入力: #[ui_component] DSL定義 ]
   ├─ 1. Parse Pass (syn) ────▶ ComponentIR (AST) へ変換
   ├─ 2. Analyze Pass ─────────▶ 循環参照検証 / Computed DAG階層化 / Viewバインディング抽出
   └─ 3. Codegen Pass (quote!) ─┬─▶ [A] 不変 State 構造体 & 純粋 Transition 実装
                                ├─▶ [B] Rayon 並列評価関数 (evaluate_computed)
                                ├─▶ [C] MCP Schema & #[guard] 連動の動的ツールフィルタリング
                                └─▶ [D] wgpu 差分ハイライトシーンビルダー

```

- **仕様一致の数学的保証：** UI上のボタンが `enabled: ctx.can_submit` で無効化される条件式と、MCPの `active_mcp_tools()` から該当ツールが除外される条件式が**全く同一の `syn::Expr` ASTノードから展開**されるため、UI表示とAI操作権限の乖離が構造上発生しない。

---

## 6. コアランタイム（`OsCoreStore`）と状態分岐・自動リベース

### 6.1 単一イベントループによる直列化と `ShadowBranch` 管理

人間からの物理入力、AIからのMCP呼び出し、非同期 `Effect` の完了通知は、すべて型付きメッセージ（`Envelope`）に正規化され、ロックフリーなMPSCチャネル経由で単一の `OsCoreStore` イベントループへ投入される。

```text
[ 人間 (UI入力) ] ───────┐
[ AI (Wasm / MCP) ] ────┼──▶ [ 統一イベントキュー (MPSC) ] ──▶ [ OsCoreStore (単一スレッド) ]
[ Effect完了通知 ] ─────┘                                            │
                                            ┌────────────────────────┴────────────────────────┐
                                            ▼                                                 ▼
                                 [ Main State (確定状態) ]                       [ ShadowBranch (承認待ち分岐) ]

```

- **人間の入力（`Origin::Human`）：** 入力遅延をゼロに保つため、原則として即座に `Main` の `Transition` を実行する。
- **AIの操作（`Origin::Agent`）：** まず `CapabilityToken` の有効期限・許可アクションを検証する。`Reversible` な操作は `Main` から $O(1)$ でフォークした `ShadowBranch` へ隔離適用し、`Irreversible` な操作に到達した時点で `pending_effect` に退避して人間の承認ゲートを起動する。

### 6.2 人間とAIが同時操作した際の自動リベース（Auto-Rebase）

AIのプレビュー承認待ち中に人間が `Main` 側の別項目を更新した場合、ランタイムは以下の手順で競合を自動解決する。

1. **操作履歴のリプレイ：** 新しい `Main` リビジョン（`Rev N+1`）をベースとして、`ShadowBranch` の `action_log` に記録されたAIの純粋遷移を順番に再適用する。
2. **`#[guard]` 条件の再検証：** リベース後の `draft_state` に対して、保留中 `Effect` のガード条件を再評価する。

- **条件を満たしたままの場合：** プレビュー差分表示だけをシームレスに更新し、承認待機を継続する。
- **人間の操作で前提が崩れた場合：** `ShadowBranch` を破棄し、MCP経由でAIへ `ConflictError` を返却して再計画を促す。

3. **原子的コミットとゼロコスト・ロールバック：**

- **承認（`ApproveBranch`）：** `draft_state` で `Main` ポインタを原子的に差し替え（$O(1)$）、保留されていた `Effect` を非同期ワーカープールへディスパッチする。
- **却下（`RejectBranch`）：** `ShadowBranch` をドロップして参照カウントを解放するだけで完了し、システム全体への副作用をゼロに保つ。

---

## 7. マルチコア・マルチスレッド並列制御（CQRS + Actorモデル）

状態の変更（Write）だけを極小の単一 `Store` ループに閉じ込め、それ以外の重たい処理を不変スナップショット（`Arc<Snapshot>`）のロックフリー共有（`ArcSwap`）によって全CPUコアへ並列分散する。

| 処理領域                    | 実行スレッド / プール            | 並列モデル・同期機構                  | 性能特性                               |
| --------------------------- | -------------------------------- | ------------------------------------- | -------------------------------------- |
| **`Transition` / `Rebase**` | `OsCoreStore`（ドメイン単位）    | 単一スレッド直列化（MPSC）            | ロック競合ゼロ・決定論的順序保証       |
| **`Computed`（派生計算）**  | Compute Pool（`rayon`）          | DAG階層並列（Work-Stealing）          | 不変参照のゼロコピー共有               |
| **レイアウト・GPU描画**     | Render Worker（120Hz）           | パイプライン並列・`ArcSwap::load()`   | 状態変更フレームのみDirty描画          |
| **MCP読取・スキーマ投影**   | MCP Router Pool                  | リクエスト単位並列・`ArcSwap::load()` | ナノ秒オーダーのロックフリー読取       |
| **`Effect`・Wasm実行**      | Async（`tokio`） / Blocking Pool | 非同期I/O・OSスレッド並列             | `CancellationToken` による即時中断可能 |

- **ドメイン間のスケールアウト：** 独立したアプリやシステムサービスごとに別々の `OsCoreStore` インスタンスを立てて異なるCPUコアに配置し、ドメインをまたぐ操作のみMCPルーターが補償トランザクション（Sagaパターン）で調停する。

---

_(Part 3 / 4 へ続く：Wasmtimeサンドボックス隔離、`wgpu` + `Taffy` レンダリングパイプライン、ユーザー空間ネットワーク＆分散同期の詳細)_
