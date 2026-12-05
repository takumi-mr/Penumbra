# Penumbra — AI-Native OS

**Penumbra** は、AI エージェントが MCP（Model Context Protocol）および型付き RPC を通じてシステムを自律操作することを第一級（First-Class）の前提として設計された、100% Safe Rust（`unsafe_code = "forbid"`）ベースの AI ネイティブ OS プロジェクトです。

アーキテクチャの全体像は [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) に 1 ページでまとまっています。詳細な全体設計は [docs/architecture_docs_part1.md](docs/architecture_docs_part1.md) 〜 [docs/architecture_docs_part4.md](docs/architecture_docs_part4.md)、個々の設計判断は [docs/adr/](docs/adr/README.md)、進捗とロードマップは [TODO.md](TODO.md)、開発ルールは [AGENTS.md](AGENTS.md) を参照してください。

---

## 設計の 4 原則

1. **Object-Capability Model（OCap）による最小権限**
   - 暗黙の権限（Ambient Authority）を排除し、HMAC-SHA256 チェーン署名（Macaroon 方式）を備えた `CapabilityToken` の暗号検証と単調縮小委譲（`attenuate`）を唯一の信頼境界とします。
   - Wasm サンドボックス内のゲスト線形メモリにはトークンや秘密鍵を一切露出せず、ホスト側 `Store` に封じ込めます。
2. **不変状態（Immutable State）と副作用の完全分離**
   - すべての状態は永続データ構造（`imbl`）で表現され、純粋な状態遷移（`Transition`）と隔離された非同期副作用（`Effect`）を厳格に分離します。
3. **単一ソースからのデュアル射影（Dual Projection）**
   - `penumbra_ui_macros`（`define_dual_actions!`）により、人間向け UI（`ViewNodeIr` の `enabled`）と AI 向け MCP（`McpToolSpec` の `guard_passed`）を全く同一の AST 式から同時生成し、仕様乖離を構造的に防ぎます。
4. **トランザクション分離と人間中心の最終承認（Human-in-the-Loop）**
   - AI の `Reversible` 操作は $O(1)$ でフォークされる `ShadowBranch` に隔離し、人間の並行操作時は自動リベース（Auto-Rebase）で整合性を保ちます。
   - `Irreversible` 操作に到達すると即実行を停止・凍結し、カーネル保護 UI（`Secure Chrome` / Layer 2）での人間承認後にのみ原子的コミットおよび非同期 `Effect` 実行を行います。

---

## リポジトリ構成

```text
Penumbra/
├── Cargo.toml                         # ワークスペース定義 & 共通厳格Lint (unsafe_code = "forbid")
├── Taskfile.yml                       # 標準タスクランナー (go-task)
├── rustfmt.toml / clippy.toml         # フォーマット・Clippy設定
├── AGENTS.md                          # 開発ガイドライン・ブランチ/PR/Conventional Commits規約
├── TODO.md                            # Milestone 0〜5 ロードマップ進捗管理
├── release-please-config.json         # release-please 設定
├── .release-please-manifest.json      # リリースバージョンマニフェスト
├── .github/workflows/
│   ├── ci.yml                         # Format / Clippy / Test & Build / Miri UB Check
│   └── release-please.yml             # 自動SemVer & CHANGELOG・Release PR生成
├── docs/
│   ├── ARCHITECTURE.md               # アーキテクチャ概要（1 ページ総覧）
│   ├── architecture_docs_part1..4.md  # 総合アーキテクチャ設計書 (v1.0)
│   └── adr/                          # Architecture Decision Records (ADR-0000〜)
├── crates/
│   ├── core/                          # 純粋コア（tokio・I/O・描画系に非依存、ADR-0030）
│   │   ├── penumbra_capability/       # Macaroon CapabilityToken・縮小委譲・Manifest
│   │   ├── penumbra_core/             # StateDomain trait・HLC・ShadowBranch・Snapshot・RiskPolicy
│   │   ├── penumbra_sys_abi/          # 安全な OS システム ABI（no_std・Capability ハンドル、ADR-0055）。ホスト実装は penumbra_hal::sys_abi
│   │   └── penumbra_ui_macros/        # Dual Projection の手続きマクロ（`define_dual_actions!`・`#[ui_component]`）
│   ├── runtime/penumbra_store/        # 単一イベントループ OsCoreStore・EffectExecutor・自動リベース・TenantRegistry（マルチテナント）・Saga 補償トランザクション
│   ├── domains/penumbra_vfs/          # VFS CoW オーバーレイ（VfsDomain・3方向マージ：Rust は Tree-sitter の AST 意味単位、TOML/JSON/Markdown は構造単位、ほかは行単位）・到達不能 blob GC・Merkle 差分葉
│   ├── domains/penumbra_demo/         # リファレンスドメイン (WorkspaceDomain)・純粋コアのテストの土台
│   ├── sandbox/penumbra_sandbox/     # SandboxBackend 抽象化（2 ティア共通のインターフェース、ADR-0064）
│   ├── sandbox/penumbra_wasm/        # PureWasm ティア（Wasmtime Fuel制限・Capabilityホスト封じ込め・Component Model（wit/））と、エミュレータ層の受け皿（ADR-0090）
│   ├── sandbox/penumbra_microvm/      # microVM ティア：VMM 非依存のハードウェア仮想化サンドボックス（ADR-0067）
│   ├── sandbox/penumbra_vmm_firecracker/  # Firecracker VMM 実装（プラットフォームのクレート）
│   ├── sandbox/penumbra_vmm_vfkit/        # vfkit（macOS）の VMM 実装（プラットフォームのクレート）
│   ├── sandbox/penumbra_guest_abi/   # ティア非依存ゲスト ABI・Cap'n Proto ワイヤー（ADR-0066）
│   ├── sandbox/penumbra_guest_agent/ # ゲスト内エージェント・VFS 作業コピー同期（ADR-0068）
│   ├── mcp/penumbra_mcp/              # JSON-RPC 2.0 MCPルーター・動的ツールフィルタリング
│   ├── net/penumbra_net/              # Semantic L7 Gateway（TLS 終端・メソッド/引数単位の Capability 検証・.proto → MCP）
│   ├── net/penumbra_sync/             # エッジ・クラウド間同期（QUIC 3 ストリーム・Protobuf・証明書ピン留め相互 TLS・Merkle 差分検証・HLC 競合解決、ADR-0044/0045/0062）
│   ├── net/penumbra_transport/        # トランスポートの Capability（ストリーム・QUIC 用 UDP のトレイト、プロセス内実装、ADR-0050）
│   ├── ipc/penumbra_ipc/              # 共有メモリのリング上のゼロコピー IPC（Cap'n Proto、ADR-0054）。ipc/penumbra_ipc_codegen は生成ツール
│   ├── console/penumbra_console/      # ループバック限定の対話型承認コンソール
│   ├── ui/penumbra_scene/             # Taffy レイアウト・ヒットテスト・Scene IR（GPU 非依存）
│   ├── ui/penumbra_compositor/        # wgpu 3 レイヤーコンポジタ・WGSL・フレームスナップショット
│   ├── ui/penumbra_shell/             # OS シェル（ミニアプリ・Secure Chrome 承認。winit ウィンドウ / DRM/KMS 全画面）
│   ├── platform/penumbra_lockdown/    # ホストシステムコール封鎖（Landlock・seccomp-bpf 拒否リスト、ADR-0040）
│   ├── hal/penumbra_hal/              # 最小 HAL：承認署名デバイス（ADR-0041）・DRM/KMS 出力・evdev 物理入力（ADR-0042 / ADR-0056）・sys_abi のホスト実装
│   └── hal/penumbra_hal_net/          # ホストのネットワーク（TCP・QUIC 用 UDP、プラットフォームのクレート、ADR-0050）
├── emulators/tinyemu/                 # エミュレータ層の TinyEMU（RISC-V）フロントエンド・ゲスト ABI の通信路と Nix ビルド（ADR-0091 / ADR-0092 / ADR-0102 / ADR-0103）
├── flake.nix / os/                    # PID 1 イメージ（最小カーネル＋initramfs）の Nix ビルドと QEMU 起動検証（ADR-0046）
└── bins/
    └── penumbrad/                     # 統合バイナリ（ブートデモ・--mcp-stdio・承認コンソール・ミニアプリ・エッジ/クラウド同期）
        ├── src/main.rs
        └── tests/it/                  # クロスクレート統合テスト（単一バイナリ。純粋テストは各クレートの tests/ に配置）
```

---

## クイックスタート

### 前提ツール

- Rust（stable、および Miri 実行用の `nightly` + `miri` + `rust-src` コンポーネント）
- C コンパイラ（VFS の AST マージに使う Tree-sitter のため。Windows は Visual Studio Build Tools の MSVC、Linux は gcc / clang、[ADR-0058](docs/adr/0058-ast-semantic-merge-with-tree-sitter.md)）
- [go-task](https://taskfile.dev/)（任意：`cargo` コマンド直接実行も可）

```bash
# Miri 用コンポーネントの導入（未導入の場合）
rustup toolchain install nightly
rustup +nightly component add miri rust-src
```

### コアブートデモの実行

```bash
task demo
# または: cargo run -p penumbrad
```

Capability 承認 → 縮小委譲 → Wasm サンドボックス隔離実行 → 人間並行操作＆自動リベース → `Secure Chrome` 凍結 → 承認＆非同期 `Effect` 完了 → 無限ループ Wasm DoS の Fuel 遮断までを一気通貫で確認できます。

### microVM デモ（Linux と KVM、Windows は WSL2、macOS は vfkit）

`penumbrad --microvm-demo` は、実 microVM の中のツールが VFS を編集し、変更が `ShadowBranch` に入り、端末で承認してから Main にコミットするまでを実行します（[ADR-0098](docs/adr/0098-microvm-demo-in-the-daemon.md)）。準備と実行の手順は、Linux は [`penumbra_vmm_firecracker` の README](crates/sandbox/penumbra_vmm_firecracker/README.md#running-the-daemon-demo)、macOS は [`penumbra_vmm_vfkit` の README](crates/sandbox/penumbra_vmm_vfkit/README.md)（[ADR-0099](docs/adr/0099-vfkit-driver-for-the-microvm-tier-on-macos.md)）を参照してください。

### MCP stdio サーバー起動

```bash
task mcp
# または: cargo run -p penumbrad -- --mcp-stdio
```

JSON-RPC 2.0（NDJSON）で `initialize` / `tools/list` / `tools/call` / `resources/list` / `resources/read` を受け付けます。

### エッジ・クラウド同期（QUIC）

2 つの `penumbrad` の間で VFS を複製します（[ADR-0053](docs/adr/0053-penumbrad-sync-modes-and-node-identity.md)）。エッジが Main を持つプライマリ、クラウドは読み取り専用のレプリカで、証明書ピン留めの相互 TLS でつなぎ、切れたら自動で再接続します。

```bash
# 1. それぞれの身元（秘密鍵を含む。0600 で作成）を作り、フィンガープリントを交換する
penumbrad --sync-identity ~/.penumbra/edge.id  --sync-fingerprint   # → EDGE_FP
penumbrad --sync-identity ~/.penumbra/cloud.id --sync-fingerprint   # → CLOUD_FP

# 2. クラウド（レプリカ）
penumbrad --sync-listen 0.0.0.0:4433 --sync-identity ~/.penumbra/cloud.id --sync-peer EDGE_FP

# 3. エッジ（プライマリ）。--vfs-root のディレクトリだけを読み書きできる状態で封鎖してマウントする
penumbrad --sync-connect 192.0.2.10:4433 --sync-identity ~/.penumbra/edge.id --sync-peer CLOUD_FP \
  --vfs-root /home/me/project
```

エッジはクラウド AI のブランチを承認するためのループバックの承認コンソールも開きます（接続コマンドを表示）。アドレスは IP アドレスで指定します。PID 1 イメージ（`--no-default-features`）には含まれません。

### PID 1 イメージ（Nix・QEMU）

`penumbrad` を init（PID 1）として起動する最小の Linux イメージを Nix で作れます（[ADR-0046](docs/adr/0046-pid1-image-with-nix.md)）。カーネルは `tinyconfig` に `os/kernel/penumbra.config` を重ねた最小構成、initramfs の `/init` はヘッドレス版 `penumbrad`（musl 静的バイナリ）です。PID 1 は疑似ファイルシステムをマウントしてから封鎖し、ブートデモを実行して電源を切ります。

```bash
nix build .#image                     # result/ に bzImage・initramfs.cpio・kernel.config
nix run .                             # QEMU で起動し、シリアルコンソールに出力
nix build .#checks.x86_64-linux.boot  # 起動検証（CI の OS Image ジョブと同じ）
```

Nix（flakes 有効）と x86_64 Linux（WSL2 可）が必要です。`/dev/kvm` があれば KVM、なければ TCG で動きます。

### DRM/KMS 全画面モード（Linux）

X11 / Wayland を使わず、コンポジタの出力を KMS で直接表示し、マウス・キーボードの物理入力（evdev）だけを人間の操作として受け付けます（[ADR-0042](docs/adr/0042-drm-kms-output-and-libinput-physical-input.md)）。表示と入力はデバイスの Capability（`penumbra_sys_abi::DeviceHal`）として取得して使います（[ADR-0056](docs/adr/0056-device-capabilities-and-evdev-input.md)）。表示サーバーの動いていない仮想コンソール（Ctrl+Alt+F3 など）から root で起動します。

```bash
sudo ./target/debug/penumbrad --kms --dev-attestation              # 出力先は自動選択
sudo ./target/debug/penumbrad --kms --kms-card /dev/dri/card1      # 出力先を指定
```

操作：マウスで UI をクリック、`A` AI 下書き、`P` AI 公開、`Y` / `Enter` 承認、`N` / `Esc` 却下、`Q` 終了。入力は `/dev/input` のデバイスをすべて読み、あとから挿したものも追います。特定のデバイスだけを使うには `--input-device /dev/input/eventN` を指定します（複数可）。C ライブラリは要りません。

### 不可逆操作の承認署名

`Irreversible` な Effect（例：リリース公開）は、承認者本人に登録された署名デバイスで承認内容に署名しないとコミットできません（[ADR-0041](docs/adr/0041-hardware-attested-approval-of-irreversible-commits.md)）。署名器は `penumbra_hal` にあり、次のどれか一つを起動時に選びます。

- `--tpm-attestation`（Linux）：TPM 2.0 の鍵で署名し、承認のたびに端末で PIN を尋ねる。初回に鍵を作り、TPM が暗号化した鍵ブロブを `~/.config/penumbra/tpm-approval.key`（`--tpm-key` で変更）に保存する。`/dev/tpmrm0`（`--tpm-device` で変更）を使えること（通常は `tss` グループ）と、端末から起動することが必要で、`--kms` とは併用できない（[ADR-0101](docs/adr/0101-tpm-approval-signer-speaking-tpm-commands-directly.md)）。実機の確認は `cargo run -p penumbra_hal --no-default-features --example tpm_check`。
- `--windows-hello-attestation`（Windows と WSL）：Windows Hello の鍵で署名し、承認のたびに PIN・指紋・顔の確認を求める。鍵は `PenumbraApproval` という名前で Windows に残り、次の起動でも使う（[ADR-0100](docs/adr/0100-windows-hello-approval-signer-with-a-persisted-rsa-key.md)）。画面にログインした状態で使う。実機の確認と鍵の削除は `windows_hello_check` の例で行う（手順はその先頭のコメント）。
- `--secure-enclave-attestation`（macOS）：Secure Enclave の鍵で署名し、承認のたびに Touch ID かパスワードを求める。鍵は起動のたびに作り直す（[ADR-0096](docs/adr/0096-secure-enclave-approval-signer-with-ephemeral-keys.md)）。
- `--dev-attestation`：起動時にメモリ上の開発用鍵を生成し、承認者の署名デバイスとして登録する（本人確認なし・開発専用）。`task demo` / `task mcp` / `task interactive` / `task mini-app` はこのフラグ付きで起動する。
- フラグなし：不可逆操作の承認は `AttestationRequired` で拒否される（ブートデモはその様子を表示する）。

### システムコール封鎖（Linux）

ヘッドレスモード（ブートデモ・`--mcp-stdio`・`--interactive`・`--approve-console`・`--sync-listen`・`--sync-connect`）は、tokio ランタイムを起動する前に自プロセスを封鎖します（[ADR-0040](docs/adr/0040-host-syscall-lockdown-with-landlock-and-seccomp.md)）。Landlock でファイルシステムアクセスを全面禁止し、seccomp-bpf で `exec`・`ptrace`・名前空間・マウントなどを拒否します。

| オプション                             | 動作                                                               |
| :------------------------------------- | :----------------------------------------------------------------- |
| （指定なし）/ `--lockdown=best-effort` | カーネルが対応する範囲で適用し、未対応の機能は警告ログに出す       |
| `--lockdown=strict`                    | Landlock（ABI v3 以上）と seccomp を両方適用できなければ起動しない |
| `--no-lockdown` / `--lockdown=off`     | 封鎖しない（デバッグ用）                                           |

同期のエッジは `--vfs-root` のディレクトリだけを読み書きできます（身元のファイルは封鎖の前に読み込みます）。

`--kms`（DRM/KMS 全画面モード）も封鎖されます。表示・入力デバイスを開いてから封鎖し、`/dev/dri`・`/dev/input` の読み書きと GPU ドライバ・Vulkan 設定の読み取りだけを許可します（[ADR-0043](docs/adr/0043-syscall-lockdown-for-the-kms-session.md)）。GPU ドライバが読み込めない場合は `--no-lockdown` で切り分けてください。

macOS / Windows では封鎖されません（`strict` は起動を拒否します）。`--mini-app`（ウィンドウモード）は封鎖の対象外です。

### 検証コマンド（PR 作成・マージ前）

```bash
task check    # fmt-check + clippy(-D warnings) + test
task verify   # fmt-check + clippy + test + miri + build
task miri     # Miri による未定義動作(UB)検査のみ実行
```

---

## CI とブランチ保護設定

`.github/workflows/ci.yml` は `main` への push / PR 時に以下の 4 ジョブを並列実行します：

1. `Format Check`（`cargo fmt --all -- --check`）
2. `Clippy Lint`（`cargo clippy --workspace --all-targets -- -D warnings`、`unsafe_code = "forbid"`）
3. `Test & Build`（`cargo test --workspace` + `cargo build --workspace`）
4. `Miri UB Check`（`MIRIFLAGS="-Zmiri-disable-isolation" cargo +nightly miri test --workspace --exclude penumbrad`）

ほかに `.github/workflows/os-image.yml` が PID 1 イメージを QEMU で起動し（`PID 1 Boot (QEMU)`）、`.github/workflows/ipc-codegen.yml` が `penumbra_ipc` の Cap'n Proto の生成コードがスキーマと一致することを確かめます（`Cap'n Proto Codegen`、ADR-0054）。

### GitHub リポジトリ推奨設定

- **Settings → Branches → Branch protection rules (`main`)**:
  - _Require a pull request before merging_ を有効化
  - _Require status checks to pass before merging_ を有効化し、上記 4 ジョブを必須に設定
  - _Allow squash merging_ のみ有効化（PR タイトルを Conventional Commits 形式で統一し、`release-please` と連携）
- **Settings → Actions → General → Workflow permissions**:
  - `release-please` が Release PR を作成できるよう _Allow GitHub Actions to create and approve pull requests_ を有効化

---

## ロードマップ

現在の進捗と次期マイルストーンの詳細は [TODO.md](TODO.md) を参照してください。

- **Milestone 0**: 開発基盤・`unsafe_code = "forbid"`・Miri・CI / `release-please`（完了）
- **Milestone 1**: ヘッドレス MCP コア＆Wasm サンドボックス（コア基盤完了・拡張タスク進行中）
- **Milestone 2**: `#[ui_component]` + `Taffy` レイアウト + `wgpu` 3 レイヤーコンポジタ
- **Milestone 3**: 最小 Linux カーネル上の PID 1 専用 OS シェル化
- **Milestone 4**: `quinn` (QUIC) + Protobuf によるエッジ主導の分散同期（実装済み：[ADR-0044](docs/adr/0044-edge-primary-main-replication-log.md) / [ADR-0045](docs/adr/0045-quic-state-sync-service.md)）＆クラウドオフロード
- **Milestone 5**: Capability マイクロカーネル化（POSIX 完全廃止）
