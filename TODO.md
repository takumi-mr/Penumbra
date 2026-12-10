# Penumbra — Milestone & TODO Tracker

本ファイルは、[docs/architecture_docs_part1.md](docs/architecture_docs_part1.md) 〜 [docs/architecture_docs_part4.md](docs/architecture_docs_part4.md) に定義された 5 段階ロードマップの進捗・残タスク・完了条件（DoD）を管理する。
すべての機能開発は [AGENTS.md](AGENTS.md) に従い、作業ブランチ＋PR（`task verify` 通過）単位で進める。

---

## Current Focus（次に取り組むタスク）

- [x] **M1 仕上げ / 品質強化**: リモートリポジトリ接続・GitHub ブランチ保護設定（`Format Check` / `Clippy Lint` / `Test & Build` / `Miri UB Check` 必須化）＋ `.gitattributes`（LF統一）＋ docs-only CI スキップ対応
- [x] **M2 着手**: `feat/taffy-layout-engine` — `Taffy` Retained Tree レイアウト＆ヒットテスト逆変換の実装
- [x] **M2 着手**: `feat/wgpu-compositor` — `wgpu` + `winit` による 3 レイヤー（Layer 0 Main / Layer 1 Shadow Diff ハッチング / Layer 2 `Secure Chrome`）合成描画
- [x] **M2 完了**: `feat/headless-gpu-test` — ソフトウェア / ヘッドレス `wgpu` バックエンド（lavapipe CI 連携）と粗グリッドテキストスナップショットによるフレーム回帰テスト

---

## 構成整理：依存方向で層分けしたクレート分割（[ADR-0030](docs/adr/0030-split-pure-core-into-dependency-layered-crates.md)）

> **Goal**: 純粋コアの非依存性（tokio・I/O・描画系なし）をクレート境界と CI で保証し、M3〜M5 の追加クレートを載せられる構成にする。各ステップは独立した `refactor/` PR とする。

- [x] `refactor/core-crate-split`: `penumbra_capability` / `penumbra_core` の切り出し、`StateDomain` から `execute_effect` を `EffectExecutor` へ分離、`task core-purity` の CI 組み込み
- [x] `refactor/macro-core-paths`: `penumbra_ui_macros` の生成パスを `crate::core_types::` から `::penumbra_core::` へ変更し、`core` 引数で上書き可能にする（外部クレートからマクロを使えるようにする、[ADR-0032](docs/adr/0032-macros-reference-core-types-via-penumbra-core.md)）
- [x] `refactor/runtime-crate-split`: `penumbra_store`（store・workers・Envelope・EffectExecutor）/ `penumbra_vfs` / `penumbra_wasm` / `penumbra_mcp` の切り出しと層チェックの拡張（[ADR-0033](docs/adr/0033-extract-runtime-layer-crates.md)）
- [x] `refactor/net-crate-split`: `l7_gateway` を `penumbra_net` へ切り出し（M4 の QUIC / gRPC 同期もここに載せる、[ADR-0036](docs/adr/0036-extract-net-and-console-crates.md)）
- [x] `refactor/console-crate-split`: `approval_console` を独立クレート `penumbra_console` として切り出し（[ADR-0036](docs/adr/0036-extract-net-and-console-crates.md)）
- [x] `refactor/ui-crate-split`: `penumbra_scene`（layout_engine・scene_ir）/ `penumbra_compositor`（gpu_compositor・WGSL・frame_snapshot）/ `penumbra_shell`（mini_app・winit）の切り出し。UI の Miri テストを各クレートへ移し `task miri` の対象に追加（[ADR-0035](docs/adr/0035-extract-ui-layer-crates.md)）
- [x] `refactor/miri-and-tests`: `penumbra_demo` の切り出し、純粋テストを各クレートの `tests/` へ移動、残りのクロスクレートテストを `tests/it/` の単一バイナリへ集約、`task miri`（軽量クレート・Windows 可）/ `task miri-full`（CI 相当）の二段化（[ADR-0034](docs/adr/0034-miri-scope-and-test-colocation.md)）
  - 解消済み: 残っていた 7 件の Miri テストも `penumbra_net` / `penumbra_console` / `penumbra_capability` へ移り、Miri が実行する 55 件はすべて `task miri` の対象になった
- [x] `refactor/remove-runtime-facade`: `os_core_runtime` の再エクスポート用ファサードを廃止し、`bins/penumbrad` へ置換（[ADR-0037](docs/adr/0037-replace-runtime-facade-with-penumbrad-binary.md)）
- [x] `chore/miri-single-tier`: `task miri-full` を廃止し、`task miri` を `--workspace --exclude penumbrad`（CI と同一コマンド）に一本化。`penumbrad` のテストが Miri で ignore されていることを `check-miri-scope.sh` で検証（[ADR-0038](docs/adr/0038-single-miri-tier.md)）

---

## マルチユーザーサポート（[ADR-0039](docs/adr/0039-tenant-registry-for-per-user-store-isolation.md)）

> **Goal**: 各ユーザーが独立した `OsCoreStore` を持つマルチテナント型の分離を実現する。

- [x] `feat/tenant-registry`: `TenantRegistry<D>` — ユーザーごとの `OsCoreStore` ライフサイクル管理（`get_or_create` / `remove` / `shutdown_all`）

---

## Milestone 0：開発基盤・安全Lint・CI / Release 自動化

- [x] Rust ワークスペース構築（`os_ui_macros` / `os_core_runtime`。後に複数クレートへ分割し、`penumbrad` に置換）
- [x] 厳格 Lint / Format 設定（`unsafe_code = "forbid"`, `clippy::pedantic`, `rustfmt.toml`, `clippy.toml`）
- [x] Miri 未定義動作（UB）チェック基盤（`miri_core.rs`, `task miri`）
- [x] `Taskfile.yml` 標準タスク（`fmt` / `lint` / `test` / `miri` / `check` / `verify` / `demo` / `mcp`）
- [x] `AGENTS.md` 開発ガイドライン策定
- [x] GitHub Actions CI（`.github/workflows/ci.yml`・docs-only スキップ対応）＆ `release-please` 設定
- [x] `.gitattributes` 追加（`* text=auto eol=lf` で Windows/Linux 改行差分を防止）
- [x] GitHub リモート設定・ブランチ保護ルール有効化（`main` 直接プッシュ禁止・CI 必須化・Squash Merge 統一）

---

## Milestone 1：ヘッドレス MCP コア＆Wasm サンドボックスの確立

> **Goal**: 既存OS上のヘッドレスプロセスとして、Capability検証・`OsCoreStore`・`ShadowBranch` 自動リベース・Wasm隔離・MCPルーター・Dual Projection の中核ループを完全動作させる。

### 完了済み

- [x] **OCap / Macaroon Capability 層**（`capability.rs`）
  - [x] `SideEffectLevel`（`ReadOnly` / `Reversible` / `Irreversible`）3段階分類
  - [x] HMAC-SHA256 チェーン署名による `CapabilityToken` と単調縮小委譲 `attenuate()`
  - [x] 事前宣言型 `CapabilityManifest` とリスクスコア算出
- [x] **不変状態・コアランタイム**（`core_types.rs` / `runtime_model.rs` / `store.rs` / `workers.rs`）
  - [x] `StateDomain` trait・`im` 永続データ構造による $O(1)$ フォーク
  - [x] 単一 MPSC イベントループ（`OsCoreStore`）と `ArcSwap` ロックフリー読取
  - [x] `Rayon` 並列 `Computed` 評価ヘルパー（Miri 時逐次フォールバック付き）
  - [x] `ShadowBranch` 隔離・人間並行操作時の **自動リベース（Auto-Rebase）**・`ConflictError` 通知
  - [x] `ApproveBranch` 原子的コミット・`CancellationToken` 付き非同期 `Effect`・`RejectBranch` ゼロコストロールバック
- [x] **Wasmtime サンドボックス**（`wasm_sandbox.rs`）
  - [x] `consume_fuel(true)` による決定論的 CPU 制限（無限ループ DoS 遮断）
  - [x] ホスト側 `WasmHostState` への `CapabilityToken` 完全封じ込め・ホスト関数ゲートウェイ（`os_mcp.*`）
- [x] **MCP ルーター & Dual Projection 基盤**（`mcp_router.rs` / `penumbra_ui_macros`）
  - [x] JSON-RPC 2.0 MCP ルーター（KVキャッシュ固定化メタツール先頭配置・動的ツールフィルタリング・`--mcp-stdio`）
  - [x] `define_dual_actions!` マクロによる UI `enabled` / MCP `guard_passed` 単一ソース同時生成
- [x] 統合テスト＆Miri UB テスト（`core_integration.rs` / `miri_core.rs`）＋ブートデモ

### 残タスク（M1 拡張・実戦強化）

- [x] `feat/cli-approval-console`: 対話型 CLI 承認コンソール（外部 MCP クライアント接続中に別ペイン/入力からリアルタイムに `ShadowBranch` 差分確認・Approve/Reject できる仕組み）
- [x] `feat/wasm-component-wit`: Wasmtime Component Model / WIT インターフェース定義のサポート（`wit/penumbra-os.wit` の `agent` ワールド・`run_component_guest`・`bindgen!` 不使用の安全な手動結線、[ADR-0025](docs/adr/0025-wasm-component-model-without-bindgen.md)）
- [x] `feat/vfs-cow-overlay`: VFS インメモリ CoW オーバーレイ（`VfsDomain` による `ShadowBranch` 隔離・自動リベース時の行単位3方向マージ・承認ゲート付きディスク読込/書出し、[ADR-0028](docs/adr/0028-vfs-cow-overlay-as-state-domain.md)）
- [x] `feat/vfs-ast-merge`: Tree-sitter による AST 意味単位マージ（Rust の `.rs` を項目・型メンバ・関数ブロック内の文単位で3方向マージし、TOML・JSON・Markdown もテーブル・オブジェクト・セクション/リスト単位で再帰統合、できなければ行単位に戻す。C ツールチェーンが必要、[ADR-0058](docs/adr/0058-ast-semantic-merge-with-tree-sitter.md) / [ADR-0077](docs/adr/0077-multi-language-and-block-ast-merge.md)）
- [x] `feat/vfs-blob-gc`: VFS の到達不能 blob のガベージコレクション
- [x] `feat/multi-domain-saga`: 複数 `OsCoreStore` ドメイン間の補償トランザクション（Saga パターン）調停（`penumbra_core::saga` の純粋回復計画と `penumbra_store::saga::SagaCoordinator`、`ShadowBranch` 隔離ステージング・承認署名連動コミット・コミット/非同期 `Effect` 失敗時の逆順補償、[ADR-0076](docs/adr/0076-multi-domain-saga-coordinator.md)）
- [x] `feat/risk-escalation`: 未知外部宛先・異常値検知に基づく動的リスクエスカレーションと自動承認ポリシー

---

## Milestone 2：宣言的 UI フレームワークと `wgpu` コンポジタの統合

> **Goal**: 既存OS上のウィンドウアプリ（`wgpu` + `winit`）として、単一の宣言的定義から `Taffy` レイアウトと 3 レイヤー Instanced GPU コンポジタ（確定UI + AIハッチング差分 + `Secure Chrome`）を 120fps で合成描画する。

- [x] `feat/ui-component-macro`: `#[ui_component]` Procedural Macro の完全版パイプライン（Parse → 循環参照検出 & Computed DAG 階層化 → State / Rayon Computed / MCP / ViewNodeIR 同時生成）
- [x] `feat/taffy-layout-engine`: `layout_engine.rs` — `Taffy` Retained Tree による Dirty ノード差分レイアウト計算（Flexbox / Grid）とヒットテスト逆変換
- [x] `feat/scene-ir`: `scene_ir.rs` — `Main` / `ShadowBranch` 差分抽出、DFS 平坦化（スクリーン座標 → NDC 変換）、Z レイヤーバケット分割、`Secure Chrome`（Layer 2）の配列最後尾強制挿入
- [x] `feat/wgpu-compositor`: `gpu_compositor.rs` + `compositor.wgsl` — `wgpu` HAL 初期化、120Hz Dirty-Rect 描画ループ、1回の Instanced Draw Call による 3 レイヤー合成（Layer 1 の WGSL 差分ハッチング模様含む）
- [x] `feat/compositor-mini-app`: 確定UI操作・AIプレビュー差分表示・`Secure Chrome` クリック承認を実演する実用ミニアプリの構築
- [x] `feat/headless-gpu-test`: ソフトウェア / ヘッドレス `wgpu` バックエンドを用いたフレームレンダリング回帰テスト（粗グリッドテキストスナップショット・許容誤差判定・GitHub Actions lavapipe 統合、[ADR-0029](docs/adr/0029-headless-gpu-snapshot-tests-and-lavapipe-ci.md)）
- [x] `feat/mini-app-text`: 5x7 のビットマップ文字でボタンの名前と下端の状態表示を描く。`Secure Chrome` にはアプリの名前ではなくカーネルの固定文言だけを描き、承認待ちの間は状態表示を出さない（[ADR-0094](docs/adr/0094-bitmap-text-and-kernel-owned-secure-chrome-text.md)）
  - [ ] 残り: タスク一覧などの本文の表示、DPI に合わせた文字の大きさ、フォントのラスタライザによる文字描画（日本語を含む）
- [x] `feat/multi-app-workspace`: 複数のアプリを 1 枚の画面にカードとして並べる（マルチプロセス対応の A）。アプリは画素ではなく `ViewNodeIr` を渡し、ID は `app:<id>/` の名前空間へ移す。アプリが出した Layer 2・`kernel:` のノードは捨て、承認枠はカーネルが 1 つだけ作って対象のアプリ名を示す。アプリごとに別のストアと `CapabilityAuthority`、クリックはカードのアプリへ、キーは選択中のアプリへ（[ADR-0095](docs/adr/0095-multiple-apps-composed-as-cards-on-one-screen.md)）
  - [ ] 残り: 承認待ちの列（2 つ目以降の承認は先の承認が済むまで待つ。ADR-0063 の承認ドック）、カードの大きさ・並べ替え・スクロール
  - [ ] B（保留）: アプリ本体（`StateDomain` の状態遷移と `project_view`）をサンドボックス（Wasm）の中で動かし、`penumbrad` を作り直さずにアプリを足せるようにする。ゲスト ABI に画面（`ViewNodeIr`）とアクションの受け渡しを足し、状態遷移の純粋性・決定性をサンドボックスで保つ方法を決める
- [x] `feat/app-launcher`: 画面からのアプリの起動・終了・再起動と、異常終了の表示。起動できるのはシェルのカタログのアプリだけで、ボタンはカーネルが作り、人間のクリックだけが操作する。停止したアプリは画面を描かず、承認枠の対象にしない（[ADR-0106](docs/adr/0106-launch-and-close-apps-with-kernel-built-controls.md)）
  - [ ] 残り: キーボードでの起動・終了、状態の永続化（終了・再起動で失われる）、非特権ランチャーとサンドボックス内のアプリ（ADR-0070）

---

## Milestone 3：最小 Linux カーネル上の「専用 OS シェル（PID 1 コンポジタ化）」

> **Goal**: X11 / Wayland WM を排除し、最小 Linux カーネル上で自作 `wgpu` コンポジタ＋`OsCoreStore` を `init`（PID 1）として直接起動し、実機 / QEMU ブート可能な AI ネイティブ OS を成立させる。

- [x] `feat/drm-kms-backend`: DRM/KMS 全画面出力（オフスクリーン描画 → ダムバッファへの CPU コピー → ページフリップ）と `libinput` 物理入力の `Origin::Human` 接続（`penumbrad --kms`、[ADR-0042](docs/adr/0042-drm-kms-output-and-libinput-physical-input.md)）
  - 残り: GBM / dma-buf ゼロコピー、seat 管理（logind / seatd・VT 切替）
  - [x] 純 Rust の evdev 入力バックエンドへの移行（libinput を外し、ホットプラグは `/dev/input` の再走査、[ADR-0056](docs/adr/0056-device-capabilities-and-evdev-input.md)）
- [x] `feat/kms-lockdown`: `--kms` モードのシステムコール封鎖（デバイスを開いてから `display_session` ポリシーで封鎖し、GPU ドライバは封鎖後に読み込む、[ADR-0043](docs/adr/0043-syscall-lockdown-for-the-kms-session.md)）
- [x] `chore/kms-hardware-check`: 実機（Intel UHD Graphics 620 / `i915` / Mesa ANV・Linux 6.1・仮想コンソール・root）で確認済み。① `kms_display` ページフリップとコンソール復帰 ② `penumbrad --kms --dev-attestation` でのカーソル移動・クリック・`A`/`P`/`Y`/`N`/`Q` と `Secure Chrome` 遮断 ③ `LockdownPolicy::display_session` 封鎖下での ANV ドライバ読み込み（追加パス不要）
  - 残り: AMD（RADV）等の別ベンダ GPU 実機での同様の確認
- [x] `feat/syscall-lockdown`: `seccomp-bpf` と `Landlock` によるホストシステムコール封鎖（`penumbra_lockdown`。Landlock でファイルシステム全面禁止＋ seccomp 拒否リスト、Linux のヘッドレスモードで既定有効、[ADR-0040](docs/adr/0040-host-syscall-lockdown-with-landlock-and-seccomp.md)）
  - [x] Landlock ABI v4 のネットワーク制限（TCP の bind / connect を承認コンソールのポートだけに限る。別ルールセットで `landlock_net` として報告し、`strict` では必須にしない、[ADR-0084](docs/adr/0084-landlock-tcp-port-rules.md)）
  - [x] PID 1 イメージの seccomp 許可リスト（イメージと同じ musl バイナリのブートデモを strace で採取。一覧外は `ENOSYS`、`clone` はスレッドのみ。QEMU の起動検証で `seccomp_allowlist=true` を確認、[ADR-0085](docs/adr/0085-seccomp-allowlist-for-the-pid1-image.md)）
  - 残り: なし（`--mini-app` は開発用のウィンドウモードとして対象外のまま、`--kms` は ADR-0043 で封鎖済み）
- [ ] `feat/legacy-a11y-bridge`: レガシー GUI アプリ向けアクセシビリティツリー（AT-SPI）→ MCP 自動ブリッジ
- [x] `feat/buildroot-image`: 最小 Linux カーネル＋PID 1 initramfs イメージ生成と QEMU 起動検証（純 Nix の flake で実装。`penumbrad` をヘッドレスの musl 静的バイナリとして `/init` に置き、封鎖下でブートデモを完走して電源を切る、[ADR-0046](docs/adr/0046-pid1-image-with-nix.md)）
  - 残り: KMS コンポジタを PID 1 で動かす（virtio-gpu・Mesa を含むイメージ）、seccomp 許可リストの採取、aarch64 イメージ、実機ブート
- [x] `feat/local-slm-offload`: 単一 Capability 内の反復探索・構文チェックをローカル軽量 SLM へオフロードするルーター機構（`penumbra_mcp::slm` / `syntax`、Macaroon 単一スコープ縮小委譲と不可逆・ワイルドカード拒否、ステップ上限付きインプロセス反復ループ、純粋構文・スキーマチェッカ、`os.describe_tool` オンデマンドスキーマ取得、[ADR-0075](docs/adr/0075-local-slm-offload-router.md)）
  - 残り: 実ローカル推論ランタイム（`penumbra_ipc` または隔離ワーカー経由）の `LocalSlmBackend` 実装、`penumbra_vfs` の Tree-sitter パーサの `SyntaxChecker` 結線

---

## Milestone 4：分散同期（QUIC / gRPC）とクラウドオフロードの実装

> **Goal**: ローカル端末（エッジ）とクラウド上の Penumbra ノードを QUIC 多重化ストリーム＋gRPC で結合し、HLC ベースの `ActionDelta` 差分同期とハードウェア署名付きクラウドオフロードを実現する。

- [x] `feat/quic-action-sync`: `net_sync.rs` — `quinn` (QUIC) + `tonic` (gRPC) による `StateSyncService` 双方向ストリーミング（Stream 0: 人間操作・承認 / Stream 1: `ShadowBranch` 差分 / Stream 2: バルクデータ）
  - [x] `feat/store-replication`: エッジ主導の Main 複製ログ（HLC 付き `ReplicationDelta`・読み取り専用レプリカ・スナップショット再同期・ダイジェスト照合、[ADR-0044](docs/adr/0044-edge-primary-main-replication-log.md)）
  - [x] `penumbra_sync`: quinn による 3 ストリーム（Protobuf、gRPC 形式のフレーム）、証明書ピン留めの相互 TLS 1.3、クラウド AI の Action 転送、スナップショット・再同期、接続移行（[ADR-0045](docs/adr/0045-quic-state-sync-service.md)。`tonic` は QUIC 非対応のため不採用）
  - [x] `feat/vfs-replication`: VFS の複製（状態のデシリアライズ、blob をスナップショットに添えて転送、[ADR-0051](docs/adr/0051-replicate-bulk-state-with-snapshots.md)）
  - [x] `feat/sync-reconnect`: keep-alive・アイドルタイムアウトによる切断検出と自動再接続（[ADR-0052](docs/adr/0052-sync-keep-alive-and-reconnection.md)）
  - [x] `feat/penumbrad-sync`: `penumbrad` への組み込み（`--sync-listen` / `--sync-connect` / `--sync-fingerprint`、0600 で保存するノードの身元、`--vfs-root` だけを許可する封鎖、[ADR-0053](docs/adr/0053-penumbrad-sync-modes-and-node-identity.md)）
  - [ ] 残り: クラウド AI がクラウドのセッション経由でエッジを操作する入口（MCP）、エッジのディスク変更の監視と再マウント
- [x] `feat/merkle-hlc-sync`: 永続データ構造の Merkle ハッシュ差分検証と HLC ベースの分散競合解決（`StateDomain::merkle_leaves`・`MerkleIndex` 差分と包含証明、VFS の blob を含むルート、スナップショットの Merkle 検証、1024 件の複製バックログによる増分追いつき、純粋な `resolve_concurrent` による LWW と `Irreversible` の人間承認エスカレーション、[ADR-0062](docs/adr/0062-merkle-diff-verification-and-hlc-conflict-resolution.md)）
  - 残り: `penumbra_sync` への組み込み（再接続時のバックログ追いつきと葉差分プロトコル）、クラウドのキュー Action を減衰トークン付き `Origin::Agent` で包む入口（MCP）、`merkle_index` の増分キャッシュ
- [x] `feat/semantic-l7-gateway`: Semantic L7 Gateway（TLS 終端、gRPC/HTTP メソッド単位・引数上限単位の Capability 検証、`.proto` → MCP ツールスキーマ自動生成、[ADR-0031](docs/adr/0031-semantic-l7-gateway.md)）
- [ ] `feat/cloud-offload-scheduler`: バッテリー残量・RTT・計算コストに基づく `Computed` / Wasm / LLM 推論の縮小委譲トークン付きクラウドオフロード
- [x] `feat/hardware-attestation`: 承認署名（ECDSA P-256）を必須とする不可逆操作コミット検証。`penumbra_hal` クレートを新設し、開発用ソフトウェア署名器（`--dev-attestation`）を実装（[ADR-0041](docs/adr/0041-hardware-attested-approval-of-irreversible-commits.md)）
- [x] `feat/hal-tpm-signer`: TPM 2.0 の鍵と PIN による承認署名器（Linux、TPM コマンドを直接組み立てる。`--tpm-attestation`、CI は swtpm で検証、[ADR-0101](docs/adr/0101-tpm-approval-signer-speaking-tpm-commands-directly.md)）
  - [ ] 残り: 鍵アテステーション（EK 証明書）、端末以外の PIN 入力（`--kms`・ウィンドウ）、署名の待ち時間を画面の描画から切り離す、PID 1 イメージの TPM ドライバ
- [x] `feat/hal-windows-hello-signer`: Windows Hello の鍵（RSA）による承認署名器。Windows と WSL から使い、鍵は固定の名前で永続化する（`--windows-hello-attestation`、[ADR-0100](docs/adr/0100-windows-hello-approval-signer-with-a-persisted-rsa-key.md)）
  - [ ] 残り: 指紋・顔認証の実機確認（PIN は確認済み）、鍵が TPM にあることの確認（鍵アテステーション）、署名の待ち時間を画面の描画から切り離す、Windows の CI ジョブ
- [x] `feat/hal-secure-enclave-signer`: Apple Secure Enclave（本人確認付き鍵）による承認署名器。鍵は起動のたびに作り、保存しない（`--secure-enclave-attestation`、[ADR-0096](docs/adr/0096-secure-enclave-approval-signer-with-ephemeral-keys.md)）
  - [ ] 残り: 鍵の永続化（プロビジョニングプロファイル付きの署名が必要）、署名の待ち時間を画面の描画から切り離す、macOS の CI ジョブ
- [ ] `feat/remote-approval-signing`: 承認 challenge を利用者の端末へ送り、端末側で署名するリモート承認（ADR-0016）と鍵アテステーション（TPM EK 証明書 / App Attest）

---

## プラットフォーム境界（Milestone 3〜4 の間に進める、[ADR-0047](docs/adr/0047-os-system-abi-boundary.md)）

> **Goal**: 上位層が OS を直接使う箇所をなくし、Milestone 5 のカーネル差し替えをバックエンドの交換だけで済むようにする。

- [x] `refactor/platform-boundary`: OS バインディングクレートへの直接依存をプラットフォームのクレート（`penumbra_hal`・`penumbra_lockdown`）に限定する CI ルール、`penumbrad` の PID 1 カーネル操作を `penumbra_hal::boot` へ移動
- [x] `feat/sys-abi-crate`: `penumbra_sys_abi`（`no_std` + `alloc`、安全なトレイト：`MemoryHal`・`IpcHal`・`TaskHal`・`DeviceHal`、`CapHandle`）の作成と `penumbra_hal` による Linux 実装（`HostPlatform`、共通の適合テスト、[ADR-0055](docs/adr/0055-sys-abi-crate-and-host-backend.md)）
  - [x] `feat/device-capabilities`: デバイスの Capability 化（表示面と入力の取得・独占・権限、`display_info`・`present`・`poll_input`、シェルの KMS モードを `DeviceHal` 経由に、[ADR-0056](docs/adr/0056-device-capabilities-and-evdev-input.md)）
  - [x] `feat/cross-process-ipc`: プロセス間のチャネルと共有メモリ（Linux では常に `SOCK_SEQPACKET` と `memfd`、ハンドルは `SCM_RIGHTS`、プロセス内オブジェクトは一度きりのトークン、最初の接続は名前付き Unix ソケット、[ADR-0057](docs/adr/0057-cross-process-channels-and-shared-memory.md)）
- [x] `refactor/transport-boundary`: 承認コンソール・L7 ゲートウェイ・同期のソケットをトランスポートのトレイトの裏へ移す（`penumbra_transport`・`penumbra_hal_net`、[ADR-0050](docs/adr/0050-transport-capability-crates.md)）
- [x] `refactor/vfs-storage-capability`: VFS のディスク書き出し（`std::fs`）をストレージ Capability の裏へ移す（[ADR-0049](docs/adr/0049-storage-capability-and-effect-context.md)）
- [x] `refactor/core-clock-entropy`: 純粋コアの壁時計（`SystemTime`）と OS 乱数（`Uuid::new_v4`）を注入された `Environment`（`Clock`・`Entropy`）へ置き換え、OS 実装は `penumbra_hal::env`。プラットフォーム外での直接利用を CI で禁止（[ADR-0048](docs/adr/0048-injected-clock-and-entropy.md)）

---

## ネイティブなバージョン履歴と Git 連携（[ADR-0059](docs/adr/0059-native-version-history-with-git-protocol-interop.md)、Proposed）

> **Goal**: Git をコアに埋め込まず、コアの状態管理（内容アドレスの不変状態・`ShadowBranch`・承認）をそのまま来歴付きのバージョン履歴に拡張し、Git は外向きのプロトコルとして話す。AI に Git を操作させない。

- [x] `feat/vfs-merkle-tree`: VFS をバイナリ対応の Merkle ツリー（バイト列の blob・名前で引くディレクトリのツリー、変わらない部分木は共有）にする。パス単位の API とマージ規則はそのまま。内部の ID は SHA-256（[ADR-0079](docs/adr/0079-binary-safe-vfs-merkle-tree.md)）
- [x] `feat/vfs-history`: Main のコミット DAG（親・ルートツリー・HLC・起点・承認者・来歴のダイジェスト）。承認されたブランチのマージでコミットを作り、人間の直接編集は作業中の状態として溜めて明示的なコミット操作で確定。巻き戻しは過去のツリーを復元する新しいコミット（履歴は書き換えない）。複製・圧縮・GC と `feat/merkle-hlc-sync` との統合
- [x] `feat/git-export`: Git 形式のオブジェクトと SHA-1 の ID への変換（対応表 `GitLinks`）、packfile、Smart HTTP での push を承認付きの `Irreversible` な Effect として実行。認証情報はホスト側の Capability（`GitRemote` / `SmartHttpRemote`）。自作（`penumbra_git`、`gix` は不採用）。実物の `git`（`fsck --strict` など）で検証（[ADR-0082](docs/adr/0082-git-export-and-import-with-a-self-written-protocol-layer.md)）
  - [ ] 残り: `penumbrad` への結線（リモートの別名・URL・認証情報の設定から `SmartHttpRemote` を作る）、`CredentialStore` と egress プロファイル・レスポンスのスクラブ（[ADR-0073](docs/adr/0073-credential-injection-and-guest-egress.md)）、プロトコル v2・SSH・複数 ref とタグ・強制 push・delta 探索
- [x] `feat/git-import`: fetch / clone で外部の履歴を VFS の履歴へ取り込む（取り込み元の ID と作者を保持、`CommitOrigin::Imported`。早送りのみ、symlink・submodule などは報告付きでスキップ、[ADR-0082](docs/adr/0082-git-export-and-import-with-a-self-written-protocol-layer.md)）
  - [ ] 残り: 分岐した履歴の統合（マージ）、スキップした項目を持つツリーの増分 fetch（Git のツリー ID から自分のツリーへの対応表）、マージコミットの 2 番目以降の親のエクスポート
- [ ] （後で）Linux 互換サンドボックス（MicroVM・virtio-fs）ができたら、既存ツール向けに作業ツリーを投影し、変更を編集とコミットとして記録する

---

## ハイブリッドなサンドボックス（[ADR-0060](docs/adr/0060-hybrid-sandbox-hardware-microvm-with-wasm-fallback.md)、Proposed）

> **Goal**: 実行環境を 1 つの抽象（`SandboxBackend`）の裏に隠し、ツール・エージェント・純粋計算は Wasm のまま、OS を要する処理（既存の Linux ツール・ビルド・環境丸ごと）はハードウェア仮想化の microVM でほぼネイティブ速度で動かす。Capability はゲストに入れない。

- [x] `feat/sandbox-backend-trait`: `penumbra_sandbox`（`SandboxBackend` / `SandboxSession`・型付きエラー・層の選択と状態の表示）と、Wasmtime を `PureWasm` 層として載せる `PureWasmBackend`（[ADR-0064](docs/adr/0064-sandbox-backend-trait-and-pure-wasm-tier.md)）
  - [x] `penumbrad` をレジストリ経由にする、VFS・ネットワークのハンドル（`VfsHandle`・`NetworkHandle`）を `SandboxSpec` に加える、Component 経路のバックエンド越しのテスト（[ADR-0078](docs/adr/0078-sandbox-spec-handles-wire-version-and-daemon-registry.md)）
  - [ ] 残り: `PureWasm` と microVM の層は `VfsHandle` を黙って無視する（エミュレータ層は拒否する）。読み取り専用やマウント先の接頭辞を指定しても効かないので、各層で強制するか拒否する。何も指定しない場合（`None`）と既定値（読み取り専用）の扱いを決めてから直す
- [x] `feat/hypervisor-probe`: Linux KVM の検出（`/dev/kvm` を封鎖前に開いて 10:232 の文字デバイスか確認）と、開いたデバイスをホストが保持する Capability として扱う（`penumbra_hal::hypervisor`、[ADR-0065](docs/adr/0065-hypervisor-probe-before-lockdown.md)）
  - [x] macOS（Hypervisor.framework）と Windows（WHP）の検出。`unsafe` を使わずシステムのツールに問い合わせる。Windows は WSL2 用の機能と Hyper-V の状態も報告する（[ADR-0097](docs/adr/0097-detect-macos-and-windows-hypervisors-through-system-tools.md)）
  - [x] macOS の microVM バックエンド: vfkit（Virtualization.framework）を外部プロセスとして使う `penumbra_vmm_vfkit`。Intel Mac の実機で `--microvm-demo` と実 VM テストを確認（[ADR-0099](docs/adr/0099-vfkit-driver-for-the-microvm-tier-on-macos.md)）
    - [ ] 残り: 読み取り専用ディスクと VMM の共通テスト、Apple Silicon、macOS の CI
  - [ ] 残り: `penumbra_sys_abi` 経由でのデバイスの受け渡し、WHP の上で動く microVM バックエンド（Windows は当面 WSL2 の KVM を使う）（`SandboxRegistry` への反映は [ADR-0078](docs/adr/0078-sandbox-spec-handles-wire-version-and-daemon-registry.md) で完了）
- [x] `feat/guest-sdk-abi`: `penumbra_guest_abi`（共通の `McpGateway`・`ipc.capnp` の `Message` に載せたワイヤ形式・ホスト側の代理 `GuestProxy`・ゲスト SDK `GuestSdk`。Wasm の Component 経路は共通ゲートウェイを使う、[ADR-0066](docs/adr/0066-guest-abi-crate-and-wire-format.md)）
  - [x] virtio-vsock のトランスポート（[ADR-0067](docs/adr/0067-microvm-tier-over-a-vmm-neutral-interface.md) / [ADR-0068](docs/adr/0068-vfs-working-copy-sync-for-microvm-guests.md)）、コアモジュール経路を共通ゲートウェイへ、ワイヤ形式のバージョン（`WIRE_VERSION = 1`、[ADR-0078](docs/adr/0078-sandbox-spec-handles-wire-version-and-daemon-registry.md)）
  - [ ] 残り: ゲストイメージ向けの SDK の配布
- [x] `feat/microvm-backend`: 外部 VMM（Firecracker）で microVM 層を実装。VMM に依存しない `Vmm` の IF と共通テスト（`penumbra_microvm`）、`MicroVmBackend`、プラットフォームクレート `penumbra_vmm_firecracker`。WSL の KVM で実 VM を起動し、vsock 越しのゲスト ABI で実ストアを操作するところまで確認（[ADR-0067](docs/adr/0067-microvm-tier-over-a-vmm-neutral-interface.md)）
  - [x] `penumbrad` への `SandboxRegistry` 組み込み・ハイパーバイザ検出結果の反映と `--firecracker-bin` / `--vm-images` 結線（[ADR-0078](docs/adr/0078-sandbox-spec-handles-wire-version-and-daemon-registry.md)）
  - [x] `penumbrad --microvm-demo`: 実 VM でのゲストの編集 → `ShadowBranch` → 端末での承認を、デーモンから実行する（`--no-lockdown` が必要。WSL2 で確認、[ADR-0098](docs/adr/0098-microvm-demo-in-the-daemon.md)）
  - [ ] 残り: 封鎖下での特権ランチャー、jailer、CI の KVM ランナー、純 Rust・safe な VMM への置き換え（共通テストを通すこと）、層ごとの起動スナップショット
- [x] `feat/microvm-vfs`: microVM のゲストを VFS につなぐ。ゲスト内の作業コピーをゲスト ABI 経由で pull / push し、変更は 1 ファイルずつ Capability 検査を通って `ShadowBranch` に入る（`penumbra_guest_abi::workspace`、ゲスト側の静的エージェント `penumbra_guest_agent`、initramfs のみで起動、[ADR-0068](docs/adr/0068-vfs-working-copy-sync-for-microvm-guests.md)）。実 VM で確認
  - [x] バイナリ・大きなツリー・増分同期（ベースラインはハッシュのみ・1 ファイルずつ・変更分だけ読む `workspace::sync`・ゲストエージェントの複数ツール実行、[ADR-0083](docs/adr/0083-binary-and-incremental-guest-working-copy-sync.md)）。実 VM で確認
  - [ ] 残り: ゲストで動く汎用ツール（コンパイラ・シェル）のイメージ、ゲストのネットワーク（L7 ゲートウェイ経由）、一覧のページング（4 MiB を超えるツリー）、作業コピーの永続化（ディスク）
- [ ] `feat/wasm-emulator-tier`: ハードウェア仮想化がない環境での OS 系処理の受け皿（Wasm 内の CPU エミュレータ、`research/linux-in-wasm` の方式 1）。遅さを明示し、配備によっては拒否
  - [x] 第 1 段階（受け皿）: 配備側が渡すエミュレータの Wasm モジュールを `EmulatedWasm` 層として実行（ホスト ABI `penumbra_emu_v1`、Capability はホスト側、Fuel・実時間・メモリ・コンソールの上限、`--emulator-module`、[ADR-0090](docs/adr/0090-emulator-tier-hosting-an-external-wasm-emulator.md)）
  - [x] 第 2 段階: TinyEMU（RISC-V）を ABI v1 へ移植し、Linux の起動・コンソール・電源オフを確認して速度を計測（`emulators/tinyemu`、`task emulator-test`、[ADR-0091](docs/adr/0091-tinyemu-as-the-first-emulator.md)）
    - [x] ゲスト Linux から `guest_call` へ届く通信路（2 本目の virtio コンソール `/dev/hvc1`）と RISC-V 向けのゲストエージェント。VFS の作業コピーを同期し、変更は `ShadowBranch` に入る（[ADR-0092](docs/adr/0092-guest-abi-channel-for-the-emulated-guest.md)）
    - [ ] 残り: エージェント以外のプログラム向けの通信路のクライアント、途中で終了したエージェントの後の通信路の再同期
    - [x] 実行がエラーで終わってもコンソール出力を読める（`SandboxSession::console` を実行前に取得する。microVM 層も同じ）
    - [ ] 残り: メモリ使用量の計測（RAM とディスクは Wasm の線形メモリに載る）
    - [x] CI でのビルドと起動の確認（`Emulator Boot (TinyEMU)` ジョブ、[ADR-0093](docs/adr/0093-boot-the-emulator-tier-in-ci.md)）。必須ステータスチェックへの設定は未実施
    - [ ] 残り: ゲストイメージの自前ビルド（デモは 2018 年の配布物を取得するだけで再配布しない。microVM 層のイメージとは非共通）
    - [ ] 残り: 速度（ホスト直接実行の 100 倍以上遅く、大半はインタプリタのエミュレーション。JIT 型のエミュレータは保留中の unkernel とあわせて扱う）
    - [ ] 保留: unkernel（AArch64）は今は扱わない。カーネルのタスク切り替えが JSPI 前提で、Wasmtime で動かせるか未確認（調べるなら Binaryen の Asyncify を最初に試す）。x86_64（Bochs / container2wasm）は命令セットが複雑なため後回し
  - [ ] 第 3 段階
    - [x] microVM 層と共通のイメージマニフェスト（`penumbra_sandbox::ImageManifest`）。大きなファイルは読み取り専用のイメージ置き場の Capability（`ImageStorage`）から位置指定で読み、エミュレータ ABI は v2 にした。TinyEMU はディスクを要求されただけ読み、書いた分だけをメモリに持つ（[ADR-0102](docs/adr/0102-shared-image-manifest-read-through-a-storage-capability.md)）
    - [x] 注入された `Clock` による時刻の import（ゲストへは 3 本目の virtio コンソール `/dev/hvc2` で渡し、ゲストエージェントが `--clock` で時計を合わせる、[ADR-0103](docs/adr/0103-give-the-emulated-guest-the-clock-but-no-entropy.md)）
    - [ ] ゲストの乱数（**現状は予測可能で、ゲスト内で鍵を作ってはならない**）: `/dev/urandom` への書き込みはデモカーネル（Linux 4.15）の出力を変えないため渡していない。エミュレータのハードウェア乱数デバイス（virtio-rng）と、そのドライバを持つ自前ビルドのゲストカーネルが必要
  - [ ] 検討: TinyEMU をやめ、RISC-V エミュレータを Rust で書き直す（`unsafe` なし・同じエミュレータ ABI。virtio-rng もその際に載せる）
  - [ ] 第 4 段階（保留）: `VfsHandle`（マウント先の接頭辞・読み取り専用）をこの層で強制して受け付ける、L7 ゲートウェイ経由のネットワーク、`penumbrad` から OS 系処理を実行する経路と許可の指定
- [ ] 層ごとの起動スナップショット（microVM のメモリの CoW 復元・Wasm の事前初期化）。層をまたいだ持ち運びはしない

---

## 承認の委譲（監視エージェント、[ADR-0061](docs/adr/0061-delegated-approval-to-supervisor-agents.md)、Proposed）

> **Goal**: 人間が決めた範囲の中で、`ShadowBranch` の承認・却下を監視エージェントに任せる。受け付けの判定はストアの純粋な方針で行い、`Irreversible` な操作は不変条件 4 のとおり人間の承認を要する（変えるには所有者の判断と AGENTS.md §0 の改訂が必要）。

- [x] `feat/approval-proofs`: `ApproveBranch` の証明を型付きにする（人間のデバイス署名／エージェントの承認 Capability＋方針評価の記録）、来歴への記録（[ADR-0086](docs/adr/0086-typed-approval-proofs-and-provenance.md)）
- [x] `feat/approval-acceptance-policy`: ストア側の受け付け方針（リスク評価と副作用レベルから、エージェントだけ・エージェント＋人間・人間だけを決める）、自己承認の拒否（ブランチのエージェント自身・同じ付与系列のトークン）、承認の回数・頻度の上限（[ADR-0088](docs/adr/0088-store-side-approval-acceptance-policy.md)）
  - [ ] 残り: 保留中のエージェント承認と回数は永続・複製しない
- [x] `feat/approval-ledger`: ブランチの承認・却下の判定台帳（追記型・ハッシュ連鎖。ツリーを変えない承認も記録し、複製・Merkle で保護、VFS のみ、[ADR-0089](docs/adr/0089-branch-decision-ledger.md)）
  - [ ] 残り: Effect の結果（`EffectSettled`）の記録、履歴を持たないドメインの記録、台帳の閲覧ツール
- [x] `feat/token-lineage`: 派生トークン間の自己承認の検出。縮小委譲は `id` を引き継ぐので `id` の比較で足りる。代わりに、ブランチへ書き込めるのを作成時のトークン（とその派生）に限り、書き込んだエージェントによる承認を拒否する（[ADR-0105](docs/adr/0105-bind-a-shadow-branch-to-its-token-and-contributors.md)）
  - [ ] 残り: 別々に発行したトークンをまとめる付与系列 ID（1 つの承認から複数のトークンを発行する経路ができたら検討）、他のトークンによるブランチの下書きの読み取り（`ReadOnly`）の制限
- [ ] `feat/supervisor-approval-tools`: 監視エージェント向けの読み取り専用のブランチの差分ビュー（作業エージェントの文章は信頼しない引用として渡す）と、承認 Capability を持つときだけ公開する `approve_branch` / `reject_branch` の MCP ツール、通知の振り分け（人間 UI・エージェント・エージェント→人間）
- [ ] `decision/standing-mandates`（所有者の判断待ち）: 人間がデバイスで事前に署名した範囲付きの委任（例：特定の宛先へ 1 万円未満・1 日 N 件まで）の中でのエージェント承認を人間の承認とみなすか。採るなら不変条件 4 の改訂と新しい ADR

---

## Milestone 5：カーネルのマイクロカーネル化（POSIX 完全廃止・純化）

> **Goal**: 上位レイヤーの POSIX 依存ゼロを維持したまま、下回りの Linux カーネルを純粋な Capability マイクロカーネル（seL4 / Zircon / Rust 製独自マイクロカーネル）へ置換する。

- [ ] `feat/hal-crate-split`: `penumbra_sys_abi` のマイクロカーネル実装 `penumbra_hal_microkernel`（DMA リングバッファ・Capability IPC・NIC DMA・IOMMU、[ADR-0047](docs/adr/0047-os-system-abi-boundary.md)）
- [ ] `feat/std-pal-port`: `penumbra_sys_abi` 上の Rust `std` ターゲット（PAL）、mio の代替、Wasmtime のカスタムプラットフォーム（必要な `unsafe` の扱いは別 ADR）
- [ ] `research/gpu-driver-on-microkernel`: マイクロカーネル上で wgpu を動かす Vulkan ドライバの調達方法（Mesa の移植・ドライバ用 VM・独自ドライバなど）
- [x] `feat/zero-copy-ipc`: 共有メモリリングバッファ上のゼロコピーバイナリ IPC（Cap'n Proto、`penumbra_ipc`。FlatBuffers は生成コードが `unsafe` のため不採用、[ADR-0054](docs/adr/0054-zero-copy-ipc-with-capnp-on-a-shared-ring.md)）
  - [ ] 残り: マイクロカーネルの共有ページ上の `SharedRegion`（`unsafe` の扱いは別 ADR）、待機・通知（`TaskHal::wait_on_address`）、MCP・同期のペイロードなど既存の JSON 経路の置き換え
- [ ] `feat/userspace-net-stack`: ユーザー空間 TCP/IP & QUIC スタック（`smoltcp` + `quinn`）の NIC DMA 直結
- [ ] `feat/microkernel-port`: UEFI ブート＋Capability マイクロカーネル上での `OsCoreStore` & `wgpu` コンポジタ起動検証
- [ ] `feat/privilege-separated-processes`: `penumbrad` を権限ごとの別プロセスに分ける（マルチプロセス対応の C：描画と入力・ストア・サンドボックスの実行役）。プロセスをまたいだハンドルの権限を強制できるマイクロカーネルの上で行う（今の Linux では権限が自己申告になり、封鎖で `exec` も禁止のため、[ADR-0057](docs/adr/0057-cross-process-channels-and-shared-memory.md) / [ADR-0095](docs/adr/0095-multiple-apps-composed-as-cards-on-one-screen.md)）

---

## 検討事項（Research / Open Questions）

> 採否が未決定の調査項目。方針が決まったら ADR を作成し、該当 Milestone のタスクへ移す。

- [ ] `research/linux-in-wasm`: Wasm サンドボックス内での Linux 実行（AI に既存 Linux ツールを安全に使わせる用途）
  - **候補方式**:
    1. CPU エミュレータの Wasm 化（container2wasm / v86 / TinyEMU 型）: 既存バイナリがそのまま動くが、ネイティブ比で数十〜100 倍以上遅い
    2. Linux カーネルの Wasm アーキテクチャ移植（nommu）: 高速化の余地はあるが研究段階で、ユーザーランドの再ビルドが必要
    3. Wasm 外の microVM / gVisor（比較対象）: ほぼネイティブ速度だが KVM 等に依存し、Wasm の隔離モデル外になる
  - **Penumbra 統合時の論点**:
    - CPU 制限: カーネル起動は命令数が膨大なため、Fuel に加えて wasmtime の epoch interruption（時間ベース中断）が必要
    - メモリ: wasm32 の 4GB 上限（必要なら memory64）
    - I/O: ディスク（virtio-blk / 9p）を VFS オーバーレイ（ADR-0028）へ接続すれば、Linux 内の変更も `ShadowBranch` 隔離＋承認ゲート経由でのみ反映できる。ネットワークは無効化または Semantic L7 Gateway 経由
  - **次のステップ**: 方式 1 の PoC で起動時間・実行速度・メモリ使用量を計測し、方式 3 と比較したうえで ADR を作成する
  - **方針案**: OS を要する処理はハードウェア仮想化の microVM を優先し、使えない環境では Wasm 内エミュレータか拒否を明示的に選ぶ（[ADR-0060](docs/adr/0060-hybrid-sandbox-hardware-microvm-with-wasm-fallback.md)、Proposed）。方式 1 の PoC はフォールバック層の評価として続ける
  - **長期方針の候補**: 頻用ツールを WASI 向けにビルドしてエミュレーションを不要にする（`architecture_docs_part3.md` §9.3 のレガシー共存方針と整合）
