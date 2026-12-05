# Penumbra アーキテクチャ概要

この文書は、Penumbra の現時点での全体アーキテクチャを一つのページにまとめたものです。目標設計の詳細は [architecture_docs_part1.md](architecture_docs_part1.md) 〜 [architecture_docs_part4.md](architecture_docs_part4.md) を、個々の設計判断とその理由は [adr/](adr/README.md) の ADR を参照してください。この文書と設計書が食い違う場合は設計書が正です。

## Penumbra とは

Penumbra は、AI エージェントが MCP（Model Context Protocol）と型付き RPC を通じてシステムを自律操作することを第一級の前提として設計された、100% Safe Rust（`unsafe_code = "forbid"`）製の AI ネイティブ OS です。人間が最終承認者として残り、AI は与えられた Capability の範囲内でのみ動く。「AI を信用するのではなく、構造的に安全にする」ことを目的とします（[ADR-0072](adr/0072-positioning-as-a-trusted-control-plane-for-agents.md)）。

現在の実装は、既存 OS（Linux / macOS / Windows）上のユーザー空間ランタイムとして動作します。最終段階で Linux カーネルを Capability マイクロカーネルに置き換えるまでを視野に入れた、段階的なロードマップ（Milestone 0〜5）に沿って開発しています。

## 4 つの不変条件

機能追加・リファクタリングで決して破ってはならない原則です（[AGENTS.md](../AGENTS.md) §0）。

1. **Object-Capability Model（OCap）の徹底** — すべての操作は HMAC チェーン署名（Macaroon 方式）付き `CapabilityToken` の検証と縮小委譲（Attenuation）を通る。トークンや秘密鍵はサンドボックスのゲストメモリに決して露出しない。
2. **不変状態と副作用の完全分離** — `StateDomain::transition` は純粋・決定論的。副作用は `Effect` データとして返し、承認後に非同期ワーカーが実行する。時計と乱数は注入された `Environment` から取る（[ADR-0048](adr/0048-injected-clock-and-entropy.md)）。
3. **単一ソースからのデュアル射影** — 人間向け UI の `enabled` と AI 向け MCP の `guard_passed` を、同一 AST 式から `penumbra_ui_macros` で同時生成する。仕様の二重管理はしない。
4. **トランザクション分離と Human-in-the-Loop** — AI の `Reversible` 操作は `ShadowBranch` に隔離し `Main` を直接変更しない。`Irreversible` 操作は `ShadowBranch` を凍結し、`Secure Chrome`（Layer 2）経由の人間承認なしにはコミットしない。

## 全体像：4 層構造

```text
┌──────────────────────────────────────────────────────────────────────────────┐
│ 第4層：UI & デュアル射影                                                     │
│  #[ui_component] 宣言的 UI ・ Taffy レイアウト ・ wgpu 3レイヤーコンポジタ     │
│  Secure Chrome（承認枠）・ ミニアプリシェル ・ DRM/KMS 全画面                 │
├──────────────────────────────────────────────────────────────────────────────┤
│ 第3層：OS コアランタイム & MCP ガバナンス                                    │
│  OsCoreStore（単一イベントループ）・ ShadowBranch / 自動リベース             │
│  MCP ルーター（動的ツールフィルタリング）・ Semantic L7 Gateway              │
│  TenantRegistry（ユーザーごとの独立 Store）・ Saga 補償トランザクション      │
├──────────────────────────────────────────────────────────────────────────────┤
│ 第2層：隔離実行 & ドメイン状態                                               │
│  SandboxBackend（PureWasm / microVM の 2 ティア）・ VFS CoW オーバーレイ     │
│  ゲスト ABI（Cap'n Proto ワイヤー）・ VFS 作業コピー同期                      │
├──────────────────────────────────────────────────────────────────────────────┤
│ 第1層：プラットフォーム境界                                                  │
│  penumbra_sys_abi（唯一の OS 境界）・ penumbra_hal / hal_net                │
│  Landlock + seccomp 封鎖 ・ 共有メモリリング IPC ・ QUIC 同期トランスポート   │
└──────────────────────────────────────────────────────────────────────────────┘
```

### データフロー（1 回の AI 操作）

```text
AI (Wasm ゲスト / MCP クライアント)
  │  CapabilityToken はホスト側 Store に封じ込められたまま
  ▼
MCP ルーター ── 動的フィルタ（有効な Capability のツールのみ提示）
  ▼
OsCoreStore（単一イベントループ）
  ├─ ReadOnly        → ロックフリーで即実行
  ├─ Reversible      → Main から O(1) フォークした ShadowBranch へ隔離
  └─ Irreversible    → 実行停止・ShadowBranch 凍結 → Secure Chrome で人間承認
  ▼
承認後: Main へ原子的コミット → Effect を非同期ワーカー（CancellationToken 付き）で実行
```

## クレート構成（現在の実装）

| 階層     | クレート                   | 役割                                                                                                                                                             |
| :------- | :------------------------- | :--------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| core     | `penumbra_capability`      | Macaroon `CapabilityToken`・縮小委譲・マニフェスト                                                                                                               |
| core     | `penumbra_core`            | `StateDomain` トレイト・HLC・`ShadowBranch`・`Snapshot`・`RiskPolicy`・Merkle 差分・競合解決                                                                     |
| core     | `penumbra_sys_abi`         | OS への唯一の安全な境界（`no_std` + `alloc`・依存ゼロ、[ADR-0047](adr/0047-os-system-abi-boundary.md) / [ADR-0055](adr/0055-sys-abi-crate-and-host-backend.md)） |
| runtime  | `penumbra_store`           | `OsCoreStore`・`EffectExecutor`・自動リベース・`TenantRegistry`（[ADR-0039](adr/0039-tenant-registry-for-per-user-store-isolation.md)）・Saga（#61）             |
| domains  | `penumbra_vfs`             | VFS CoW オーバーレイ・3 方向 AST マージ（[ADR-0058](adr/0058-ast-semantic-merge-with-tree-sitter.md)）・到達不能 blob GC                                         |
| domains  | `penumbra_demo`            | リファレンスドメイン（WorkspaceDomain）                                                                                                                          |
| sandbox  | `penumbra_sandbox`         | `SandboxBackend` 抽象化（[ADR-0064](adr/0064-sandbox-backend-trait-and-pure-wasm-tier.md)）                                                                      |
| sandbox  | `penumbra_wasm`            | Wasmtime・Fuel 制限・Capability 封じ込め・Component Model                                                                                                        |
| sandbox  | `penumbra_microvm`         | VMM 非依存の microVM ティア（[ADR-0067](adr/0067-microvm-tier-over-a-vmm-neutral-interface.md)）                                                                 |
| sandbox  | `penumbra_vmm_firecracker` | Firecracker VMM 実装                                                                                                                                             |
| sandbox  | `penumbra_guest_abi`       | ティア非依存ゲスト ABI・Cap'n Proto ワイヤー（[ADR-0066](adr/0066-guest-abi-crate-and-wire-format.md)）                                                          |
| sandbox  | `penumbra_guest_agent`     | ゲスト内エージェント・VFS 作業コピー同期（[ADR-0068](adr/0068-vfs-working-copy-sync-for-microvm-guests.md)）                                                     |
| mcp      | `penumbra_mcp`             | JSON-RPC 2.0 MCP ルーター・動的ツールフィルタリング・SLM オフロード（#60）                                                                                       |
| net      | `penumbra_net`             | Semantic L7 Gateway（TLS 終端・メソッド/引数単位の Capability 検証・`.proto`→MCP）                                                                               |
| net      | `penumbra_sync`            | QUIC 3 ストリームの `StateSyncService`・Protobuf・ピン留め相互 TLS（[ADR-0045](adr/0045-quic-state-sync-service.md)）                                            |
| net      | `penumbra_transport`       | トランスポート Capability（[ADR-0050](adr/0050-transport-capability-crates.md)）                                                                                 |
| ipc      | `penumbra_ipc`             | 共有メモリリング上のゼロコピー IPC（[ADR-0054](adr/0054-zero-copy-ipc-with-capnp-on-a-shared-ring.md)）                                                          |
| ipc      | `penumbra_ipc_codegen`     | Cap'n Proto 生成ツール（`task ipc-codegen`）                                                                                                                     |
| console  | `penumbra_console`         | ループバック限定の対話型承認コンソール                                                                                                                           |
| ui       | `penumbra_scene`           | Taffy レイアウト・ヒットテスト・Scene IR                                                                                                                         |
| ui       | `penumbra_compositor`      | wgpu 3 レイヤーコンポジタ・WGSL・フレームスナップショット                                                                                                        |
| ui       | `penumbra_shell`           | OS シェル（ミニアプリ・winit / DRM-KMS 全画面）                                                                                                                  |
| macros   | `penumbra_ui_macros`       | `#[ui_component]` と Dual Projection のコード生成                                                                                                                |
| platform | `penumbra_lockdown`        | Landlock + seccomp-bpf 封鎖（[ADR-0040](adr/0040-host-syscall-lockdown-with-landlock-and-seccomp.md)）                                                           |
| hal      | `penumbra_hal`             | 最小 HAL：署名デバイス・DRM/KMS・evdev・`sys_abi` ホスト実装                                                                                                     |
| hal      | `penumbra_hal_net`         | ホストネットワーク（TCP・QUIC 用 UDP）                                                                                                                           |
| bins     | `penumbrad`                | 統合バイナリ（デモ・MCP stdio・承認コンソール・同期・KMS）                                                                                                       |

依存の方向は上の表の階層に従い、OS バインディング（`libc`・`rustix`・`windows` 等）を持てるのはプラットフォームのクレート（`penumbra_hal`・`penumbra_hal_net`・`penumbra_lockdown`・`penumbra_vmm_firecracker`・`penumbra_guest_agent`）だけです。`task core-purity` と CI がこれを検証します。ホストのファイルシステム・ネットワーク・時計・乱数は、いずれも起動時に渡された Capability 経由でのみ使えます（[ADR-0049](adr/0049-storage-capability-and-effect-context.md) / [ADR-0050](adr/0050-transport-capability-crates.md) / [ADR-0048](adr/0048-injected-clock-and-entropy.md)）。

## 主要サブシステム

### Capability セキュリティ（`penumbra_capability`）

プロセス ID ではなく「このタスクのために委譲されたトークン（対象リソース・許可アクション・有効期限・副作用上限）」が唯一の信頼境界です。トークンは HMAC-SHA256 チェーン署名（Macaroon 構造）で検証され、派生トークンは元より狭い範囲にしかならない縮小委譲のみが可能です（[ADR-0001](adr/0001-object-capability-security-with-macaroon-tokens.md)）。プロンプトインジェクションで AI の思考が乗っ取られても、スコープ外の呼び出しは境界で物理的に拒否されます。

副作用は 3 段階に分類され、それぞれ挙動が変わります。

| レベル         | 例                       | 挙動                                                                                                              |
| :------------- | :----------------------- | :---------------------------------------------------------------------------------------------------------------- |
| `ReadOnly`     | 検索・状態取得           | Capability 検証後、即実行                                                                                         |
| `Reversible`   | テキスト編集・仮書込     | `ShadowBranch` に隔離・差分ハイライト表示                                                                         |
| `Irreversible` | 決済・公開・本番デプロイ | 実行停止・凍結 → `Secure Chrome` で人間承認（[ADR-0002](adr/0002-side-effect-levels-and-human-approval-gate.md)） |

### 状態とトランザクション（`penumbra_core` / `penumbra_store`）

すべての状態は `imbl` の永続データ構造で、`ShadowBranch` のフォークは $O(1)$ です。人間の入力・AI の操作・Effect 完了通知はすべて `Envelope` に正規化され、単一イベントループの `OsCoreStore` で直列化されます（[ADR-0003](adr/0003-single-writer-store-with-lock-free-snapshots.md)）。読み取りは `ArcSwap` で全コアへロックフリーに公開（CQRS）。

AI の承認待ちブランチは、人間の並行操作に対して自動リベースされます：遷移をリプレイし、`#[guard]` 条件を再検証し、前提が壊れていれば破棄して `ConflictError` を返します（[ADR-0005](adr/0005-shadow-branches-with-auto-rebase.md)）。ドメインをまたぐ操作は Saga パターンの補償トランザクションで調停されます（#61）。ユーザーごとに完全独立した `OsCoreStore` を持つマルチテナントも `TenantRegistry` で実装済みです（[ADR-0039](adr/0039-tenant-registry-for-per-user-store-isolation.md)）。

### サンドボックスの 2 ティア（`penumbra_sandbox` / `penumbra_wasm` / `penumbra_microvm`）

コード実行は 2 段構えです（[ADR-0060](adr/0060-hybrid-sandbox-hardware-microvm-with-wasm-fallback.md)）。ポータブルな `PureWasm` ティア（Wasmtime・AOT・Fuel 制限）と、ハードウェア仮想化の microVM ティア（Firecracker、[ADR-0067](adr/0067-microvm-tier-over-a-vmm-neutral-interface.md)）です。両ティアは共通のゲスト ABI（Cap'n Proto ワイヤー、[ADR-0066](adr/0066-guest-abi-crate-and-wire-format.md)）で同じように見え、microVM ゲストは VFS の作業コピー同期（[ADR-0068](adr/0068-vfs-working-copy-sync-for-microvm-guests.md)）でファイルに届きます。ハードウェア仮想化は封鎖の前にプローブし、開いたデバイスを Capability として保持します（[ADR-0065](adr/0065-hypervisor-probe-before-lockdown.md)）。

### MCP ガバナンス（`penumbra_mcp` / `penumbra_net`）

MCP ルーターは現在アクティブな Capability に紐づくツールスキーマのみを LLM に提示し、トークン消費とハルシネーションを減らします（[ADR-0008](adr/0008-mcp-router-pinned-meta-tools-and-dynamic-filtering.md)）。単一 Capability 内の反復探索はローカル SLM にオフロードされます（#60）。外部 gRPC / HTTP は Semantic L7 Gateway で TLS を終端し、メソッド単位・引数上限単位で Capability 検証されます（[ADR-0031](adr/0031-semantic-l7-gateway.md)）。

### 分散同期（`penumbra_sync`）

エッジ（Main を持つプライマリ）とクラウド（読み取り専用レプリカ）を QUIC の 3 ストリーム（人間操作 / AI 差分 / バルクデータ）でつなぎます（[ADR-0044](adr/0044-edge-primary-main-replication-log.md) / [ADR-0045](adr/0045-quic-state-sync-service.md)）。永続状態は Merkle ハッシュ木で差分検証し（VFS の `vfs:file:` / `vfs:persisted:` / `vfs:blob:` 葉、[ADR-0062](adr/0062-merkle-diff-verification-and-hlc-conflict-resolution.md)）、競合は HLC とノード ID の全順序による per-resource LWW で解決します。リモートの `Irreversible` 操作は自動適用せず人間承認を要求します。

### UI と Secure Chrome（`penumbra_ui_macros` / `penumbra_scene` / `penumbra_compositor` / `penumbra_shell`）

`#[ui_component]` が State / Computed / Transition / Effect の宣言から、不変 State・Rayon 並列評価・MCP スキーマ・差分シーンビルダーを一括生成します（[ADR-0024](adr/0024-ui-component-proc-macro-pipeline.md)）。wgpu コンポジタは 1 回の描画で 3 レイヤー（確定 UI / AI 差分ハッチング / カーネル保護枠）を合成し、`Secure Chrome` は Z オーダー最前面にコンポジタ自身が強制注入するため一般アプリが覆い隠せません（[ADR-0017](adr/0017-wgpu-three-layer-compositor.md) / [ADR-0011](adr/0011-taffy-retained-layout-engine.md)）。Linux では X11 / Wayland を使わず DRM/KMS に直接出力し、evdev の物理入力だけを受け付けます（[ADR-0042](adr/0042-drm-kms-output-and-libinput-physical-input.md) / [ADR-0056](adr/0056-device-capabilities-and-evdev-input.md)）。

### プラットフォーム封鎖（`penumbra_lockdown` / `penumbra_hal`）

ヘッドレスモードは tokio を起動する前に Landlock（ファイルシステム全面禁止）と seccomp-bpf（`exec`・`ptrace`・名前空間拒否）で自プロセスを封鎖します（[ADR-0040](adr/0040-host-syscall-lockdown-with-landlock-and-seccomp.md)）。KMS セッションは `/dev/dri`・`/dev/input` と GPU ドライバ設定の読み取りだけを許可します（[ADR-0043](adr/0043-syscall-lockdown-for-the-kms-session.md)）。不可逆 Effect のコミットには承認者に登録された署名デバイスの署名が必須です（[ADR-0041](adr/0041-hardware-attested-approval-of-irreversible-commits.md)）。

## 品質基盤

- `unsafe_code = "forbid"` をワークスペース全体で強制し、純粋コアは Miri で UB を継続検証（[ADR-0013](adr/0013-forbid-unsafe-and-verify-with-miri.md) / [ADR-0038](adr/0038-single-miri-tier.md)）。
- Clippy pedantic を警告ゼロで通すこと。
- 新機能・セキュリティ境界の変更には正常系と拒否/異常系の両方のテストを必須とする。
- Conventional Commits + release-please による自動 SemVer リリース。

## ロードマップ（Milestone 0〜5）

| Milestone | 内容                                                  | 状態                                                                               |
| :-------- | :---------------------------------------------------- | :--------------------------------------------------------------------------------- |
| 0         | 開発基盤（CI・Miri・`unsafe` 禁止・release-please）   | 完了                                                                               |
| 1         | ヘッドレス MCP コア & サンドボックス                  | コア基盤完了、拡張タスク進行中                                                     |
| 2         | `#[ui_component]` + Taffy + wgpu 3 レイヤーコンポジタ | 進行中                                                                             |
| 3         | 最小 Linux カーネル上の PID 1 専用 OS シェル          | 進行中（Nix イメージ・QEMU 検証済み、[ADR-0046](adr/0046-pid1-image-with-nix.md)） |
| 4         | QUIC 分散同期 & クラウドオフロード                    | 実装済み（ADR-0044/0045/0051/0052/0062）                                           |
| 5         | Capability マイクロカーネル化（POSIX 完全廃止）       | 未着手（[ADR-0047](adr/0047-os-system-abi-boundary.md) が差し替え境界を定義）      |

進捗の詳細は [TODO.md](../TODO.md) を参照してください。

## 関連ドキュメント

- [設計書 Part 1](architecture_docs_part1.md)（基本思想・Capability・全体構造）
- [設計書 Part 2](architecture_docs_part2.md)（宣言的 UI・コアランタイム・並列制御）
- [設計書 Part 3](architecture_docs_part3.md)（サンドボックス・コンポジタ・ネットワーク）
- [設計書 Part 4](architecture_docs_part4.md)（クレート構成・ロードマップ）
- [ADR 一覧](adr/README.md)
- [開発ルール（AGENTS.md）](../AGENTS.md)
