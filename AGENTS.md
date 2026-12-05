# Penumbra — AI-Native OS Development Guidelines (`AGENTS.md`)

本ドキュメントは、Penumbra（AIネイティブOS）リポジトリにおける人間開発者および AI エージェント共通の開発ルール・ワークフロー・品質基準を定義する。
アーキテクチャの全体設計は `architecture_docs_part1.md` 〜 `architecture_docs_part4.md` を正とし、個々の設計判断とその理由は `docs/adr/` の ADR（Architecture Decision Record）に記録する（§7）。
`CLAUDE.md` は本ファイルへのシンボリックリンクである（ADR-0021）。ルールの変更は必ず `AGENTS.md` を編集し、`CLAUDE.md` を直接編集しない。

---

## 0. アーキテクチャ不変条件（Non-Negotiable Invariants）

機能追加・リファクタリング時は、以下の4原則を絶対に破壊してはならない。

1. **Object-Capability Model（OCap）の徹底**
   - 暗黙の権限（Ambient Authority）を導入しない。すべての AI 操作は `CapabilityToken` の暗号検証と縮小委譲（Attenuation）を通過させる。
   - Wasm サンドボックスのゲスト線形メモリに `CapabilityToken` や秘密鍵を絶対に露出させない（ホスト側 `Store` に封じ込める）。
2. **不変状態（Immutable State）と副作用の完全分離**
   - `StateDomain::transition` は完全に純粋・決定論的とし、非同期処理・外部 I/O・時刻取得・乱数生成を行わない。
   - 副作用は必ず `Effect` データとして返し、承認後に非同期ワーカープール（`CancellationToken` 付き）で実行する。
3. **単一ソースからのデュアル射影（Dual Projection）**
   - 人間向け UI（`ViewNodeIr` の `enabled`）と AI 向け MCP（`McpToolSpec` の `guard_passed`）の判定条件を二重管理しない。必ず `penumbra_ui_macros` により同一 AST 式から同時生成する。
4. **トランザクション分離と人間中心の最終承認（Human-in-the-Loop）**
   - AI の `Reversible` 操作は `ShadowBranch` に隔離し、`Main` を直接変更しない。
   - `Irreversible` 操作は即実行を停止して `ShadowBranch` を凍結し、カーネル保護 UI（`Secure Chrome` / Layer 2）経由の人間承認なしにコミットしない。

---

## 1. ブランチ戦略・Gitワークフロー

### 1.1 メインブランチ (`main`)

- **常にビルド・テスト・Lintがすべてパスする安定版コードベース**として維持する。
- `main` ブランチへの直接プッシュは**禁止**とする（初期セットアップ完了後は例外なし）。GitHub のブランチ保護（PR 必須・必須ステータスチェックの通過）でこれを強制する。
- すべての機能開発・修正・ドキュメント変更は、必ず下記の命名規則に従った作業ブランチを作成し、**Pull Request (PR) 経由でのみ `main` にマージ**する。

### 1.2 作業ブランチ命名規則

Conventional なプレフィックスを用いた以下の命名規則を厳守する（`release-please` との親和性を保つため）：

- `feat/<feature-name>`: 新機能開発（例: `feat/wgpu-compositor`, `feat/vfs-cow-overlay`, `feat/quic-action-sync`）
- `fix/<bug-name>`: バグ修正（例: `fix/auto-rebase-guard`, `fix/wasm-fuel-accounting`, `fix/mcp-schema-filter`）
- `refactor/<scope>`: リファクタリング（例: `refactor/capability-macaroon`, `refactor/store-envelope`）
- `docs/<topic>`: ドキュメント追加・改訂（例: `docs/architecture-update`, `docs/agents-guidelines`）
- `chore/<task>`: ビルド構成・CI/CD・Lint・Taskfile・依存パッケージ更新（例: `chore/lint-setup`, `chore/release-please`, `chore/ci-pipeline`）

---

## 2. コミットメッセージ規約 & Release Please 対応

### 2.1 Conventional Commits の徹底

コミットメッセージおよび PR タイトルは **Conventional Commits** 形式に完全準拠する。これにより **`release-please`** によるセマンティックバージョニング（SemVer）の自動判定と `CHANGELOG.md` の自動生成を可能にする。

```text
<type>(<optional scope>): <description>

[optional body]

[optional footer(s)]
```

#### 主な `<type>` 一覧とバージョニングへの影響

| Type       | 用途                                 | `release-please` での扱い                        |
| :--------- | :----------------------------------- | :----------------------------------------------- |
| `feat`     | 新機能の追加                         | Minor バージョンアップ (`0.x.0`) / CHANGELOG記載 |
| `fix`      | バグ修正                             | Patch バージョンアップ (`0.0.x`) / CHANGELOG記載 |
| `perf`     | パフォーマンス改善                   | Patch バージョンアップ / CHANGELOG記載           |
| `refactor` | 機能変更を伴わないコード改善         | CHANGELOG非表示（または設定により内部変更枠）    |
| `docs`     | ドキュメントのみの変更               | リリーストリガー対象外                           |
| `test`     | テストコードの追加・修正             | リリーストリガー対象外                           |
| `chore`    | ビルド・ツール・Lint・依存関係の更新 | リリーストリガー対象外                           |

#### 推奨 `<scope>` 一覧

- `capability`: OCap トークン・Macaroon 検証・マニフェスト
- `store`: `OsCoreStore`・`ShadowBranch`・自動リベース・`Effect` 実行
- `wasm`: `Wasmtime` サンドボックス・Fuel 制限・ホスト関数ゲートウェイ
- `mcp`: MCP ルーター・動的ツールフィルタリング・JSON-RPC
- `macros`: `penumbra_ui_macros`・Dual Projection コード生成
- `compositor`: `Taffy` レイアウト・`wgpu` コンポジタ・`Secure Chrome`
- `net`: QUIC / gRPC 同期・Semantic L7 Gateway
- `ci` / `deps` / `docs`: インフラ・依存関係・ドキュメント

- **破壊的変更（Breaking Changes）**: `<type>!:`（例: `feat(store)!: change StateDomain::transition output signature`）またはフッターに `BREAKING CHANGE:` を記載する。

---

## 3. Pull Request (PR) とマージ方針

1. **単一責任の原則 (Single Responsibility Principle)**:
   - 1つの PR は1つの明確な目的（単一の機能追加、単一のバグ修正、または単一のリファクタリング）のみを扱い、**レビューしやすい小さな粒度**を維持する。
   - 無関係なフォーマット変更や別機能の修正を同一 PR に混在させない。
2. **PR タイトル**:
   - Squash マージ時にそのまま `main` ブランチのコミットメッセージとなるため、**PR タイトル自体を Conventional Commits 形式（例: `feat(compositor): add 3-layer instanced wgpu pipeline`）で記述**する。
3. **マージ方式**:
   - 原則として **Squash and Merge** を採用する。作業ブランチ内の試行錯誤コミットを1つのクリーンな Conventional Commit に統合して `main` の履歴を美しく保ち、`release-please` が正確に解析できるようにする。
4. **マージ前チェック**:
   - PR 作成前およびマージ前に、必ず `task check`（または `task verify`）を実行し、すべてのビルド・型チェック・Lint・テストがパスしていることを確認する。

---

## 4. コーディング規約・Lint・安全ルール

### 4.1 ワークスペース共通 Lint ポリシー

ルート `Cargo.toml` の `[workspace.lints]` と `clippy.toml` / `rustfmt.toml` をすべてのクレートで継承する（各クレートの `Cargo.toml` に `[lints] workspace = true` を必須とする）。

- **フォーマット**: `cargo fmt --all -- --check` 準拠（`rustfmt.toml` 固定）。
- **Clippy**: `cargo clippy --workspace --all-targets -- -D warnings` が **警告ゼロ** で通ること（`clippy::all` + `clippy::pedantic` ベース）。
- **メモリ安全の強制（`unsafe` 完全禁止 + Miri）**:
  - ルート `Cargo.toml` の `[workspace.lints.rust]` で `unsafe_code = "forbid"` を強制し、メモリ安全でないコードを書けないようにする（クレート内での `#[allow(unsafe_code)]` も不可）。
  - 純粋 Rust コアロジック（Capability 検証・不変状態遷移・差分抽出・Dual Projection・HLC 等）は `task miri`（`penumbrad` 以外の全クレート。CI と同一コマンドで、Windows でも実行可）で未定義動作（UB）が無いことを継続検証する（[ADR-0034](docs/adr/0034-miri-scope-and-test-colocation.md) / [ADR-0038](docs/adr/0038-single-miri-tier.md)）。
- **プラットフォーム境界（OS への直接依存の禁止）**（[ADR-0047](docs/adr/0047-os-system-abi-boundary.md)）:
  - OS のバインディングクレート（`libc`・`rustix`・`nix`・`winapi`・`windows-sys`・`windows`・`security-framework`・`security-framework-sys`）を直接依存に持てるのは、プラットフォームのクレート（`penumbra_hal`・`penumbra_hal_net`・`penumbra_lockdown`・`penumbra_vmm_firecracker`・`penumbra_vmm_vfkit`・`penumbra_guest_agent`。VMM のクレートは VMM のプロセス・ファイル・Unix ソケットを、`penumbra_guest_agent` はゲスト内の OS をそれぞれ直接扱う、[ADR-0067](docs/adr/0067-microvm-tier-over-a-vmm-neutral-interface.md) / [ADR-0068](docs/adr/0068-vfs-working-copy-sync-for-microvm-guests.md) / [ADR-0099](docs/adr/0099-vfkit-driver-for-the-microvm-tier-on-macos.md)）だけとする（`task core-purity` / CI で検証）。上位層は HAL と `penumbra_sys_abi`（Capability ハンドル指向の安全なトレイト。`no_std` + `alloc` で依存なし。ホスト実装は `penumbra_hal::sys_abi::HostPlatform`、[ADR-0055](docs/adr/0055-sys-abi-crate-and-host-backend.md)）を通じて OS を使う。`penumbra_sys_abi` に依存を足したり `std` を使ったりしない（CI で検証）。新しいバックエンドは `conformance` 機能の共通テストを通す。
  - 壁時計と乱数は注入された `penumbra_capability::env::Environment`（`Clock`・`Entropy`）から取る。プラットフォームのクレート以外の `src/` での `SystemTime::now`・`Uuid::new_v4`・`getrandom::` は CI で拒否される（[ADR-0048](docs/adr/0048-injected-clock-and-entropy.md)）。
  - ホストのファイルシステムは、起動時に渡されたストレージの Capability（`penumbra_capability::storage::TreeStorage`。Effect の実行コンテキスト `EffectExecutor::Context` 経由）を通じてだけ使う。プラットフォームのクレート以外の `src/` での `std::fs` は CI で拒否される（[ADR-0049](docs/adr/0049-storage-capability-and-effect-context.md)）。
  - ネットワークは、起動時に渡されたトランスポート（`penumbra_transport` の `StreamNetwork`・`quic::DatagramNetwork`。ホストの実装は `penumbra_hal_net::HostNetwork`）を通じてだけ使う。プラットフォームのクレート以外の `src/` での `tokio::net`・`std::net::{TcpListener, TcpStream, UdpSocket}`・`quinn::Endpoint::{client, server}` は CI で拒否される（[ADR-0050](docs/adr/0050-transport-capability-crates.md)）。
- **パニック・デッドロック防止**:
  - プロダクションコードでの `.unwrap()` (`clippy::unwrap_used`)、`dbg!()`、`todo!()`、`unimplemented!()` を禁止し、`Result` / `?` または不変条件を明示した `.expect("...")` を使う（テストコード内は `clippy.toml` で許容）。
  - `clippy::await_holding_lock = "deny"` により非同期タスク内でのロック保持デッドロックを防止する。
- **公開 API 品質**:
  - `missing_debug_implementations = "warn"` および `unreachable_pub = "warn"` を満たすこと。

### 4.2 テスト基準

- 新機能・バグ修正・セキュリティ境界の変更には、必ずユニットテストまたは統合テスト（各クレートの `tests/`、複数クレートにまたがるものは `bins/penumbrad/tests/it/`）を追加する。
- 特に Capability 検証、自動リベース競合、Wasm Fuel 制限、Dual Projection 一致性に関わる変更では、**正常系と拒否/異常系の両方**をテストする。
- Miri 非対応の OS スレッド / Cranelift JIT を用いるテストには `#[cfg_attr(miri, ignore = "...")]` を付与し、純粋 Rust ロジックのテストは、対応するクレートの `tests/` に置く（`task miri` が `penumbrad` 以外の全クレートを対象にする）。`bins/penumbrad/tests/` のクロスクレート統合テストはすべて `#[cfg_attr(miri, ignore = "...")]` を付与する（`task miri` の事前チェック `check-miri-scope.sh` と CI が検証する）。

---

## 5. 開発・検証コマンド & CI / Release 自動化

`Taskfile.yml`（[go-task](https://taskfile.dev/)）を標準タスクランナーとして使用する。

| コマンド              | 内容                                                                                                                                                                                                       | 等価な `cargo` コマンド                                                                                                                     |
| :-------------------- | :--------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | :------------------------------------------------------------------------------------------------------------------------------------------ |
| `task fmt`            | コードフォーマット適用                                                                                                                                                                                     | `cargo fmt --all`                                                                                                                           |
| `task fmt-check`      | フォーマット差分チェック                                                                                                                                                                                   | `cargo fmt --all -- --check`                                                                                                                |
| `task fmt-md`         | Markdown フォーマット適用（Prettier、`docs/adr/`・`CHANGELOG.md`・`CLAUDE.md` は除外）                                                                                                                     | `npx --yes prettier@3 --write "**/*.md"`                                                                                                    |
| `task fmt-md-check`   | Markdown フォーマット差分チェック                                                                                                                                                                          | `npx --yes prettier@3 --check "**/*.md"`                                                                                                    |
| `task lint`           | Clippy 厳格チェック（`unsafe_code = "forbid"`・警告エラー扱い）                                                                                                                                            | `cargo clippy --workspace --all-targets -- -D warnings`                                                                                     |
| `task test`           | ワークスペース全テスト実行                                                                                                                                                                                 | `cargo test --workspace`                                                                                                                    |
| `task miri`           | Miri による UB チェック（`penumbrad` 以外の全クレート。CI と同一コマンド。Windows でも動作）                                                                                                               | `bash .github/scripts/check-miri-scope.sh && MIRIFLAGS="-Zmiri-disable-isolation" cargo +nightly miri test --workspace --exclude penumbrad` |
| `task core-purity`    | クレート依存の層構造チェック（[ADR-0030](docs/adr/0030-split-pure-core-into-dependency-layered-crates.md) / [ADR-0033](docs/adr/0033-extract-runtime-layer-crates.md)）                                    | `bash .github/scripts/check-core-purity.sh`                                                                                                 |
| `task check`          | `fmt-check` + `lint` + `core-purity` + `test`（高速プレチェック）                                                                                                                                          | —                                                                                                                                           |
| `task verify`         | `fmt-check` + `lint` + `core-purity` + `test` + `miri` + `build`（マージ前必須）                                                                                                                           | —                                                                                                                                           |
| `task demo`           | OS コアブートデモ実行                                                                                                                                                                                      | `cargo run -p penumbrad`                                                                                                                    |
| `task mcp`            | MCP stdio サーバー起動                                                                                                                                                                                     | `cargo run -p penumbrad -- --mcp-stdio`                                                                                                     |
| `task guest-kernel`   | vfkit（macOS の microVM 層）向けのゲストカーネル `bzImage` を Nix でビルド（[ADR-0099](docs/adr/0099-vfkit-driver-for-the-microvm-tier-on-macos.md)。x86_64 Linux の Nix が必要）                          | `nix build .#guest-kernel`                                                                                                                  |
| `task os-image`       | PID 1 イメージ（最小カーネル＋initramfs）を Nix でビルド（[ADR-0046](docs/adr/0046-pid1-image-with-nix.md)。Nix が必要）                                                                                   | `nix build .#image`                                                                                                                         |
| `task os-boot`        | PID 1 イメージを QEMU で起動して検証（CI の `OS Image` と同じ）                                                                                                                                            | `nix build .#checks.x86_64-linux.boot -L`                                                                                                   |
| `task emulator`       | TinyEMU のエミュレータモジュールとデモ用 Linux イメージを Nix でビルド（[ADR-0091](docs/adr/0091-tinyemu-as-the-first-emulator.md)。Nix が必要）                                                           | `nix build .#tinyemu-demo`                                                                                                                  |
| `task emulator-agent` | RISC-V 向けのゲストエージェントと、それを実行するイメージをビルド（[ADR-0092](docs/adr/0092-guest-abi-channel-for-the-emulated-guest.md)。Nix と `rustup target add riscv64gc-unknown-linux-musl` が必要） | `cargo build --release -p penumbra_guest_agent --target riscv64gc-unknown-linux-musl` ほか                                                  |
| `task emulator-test`  | エミュレータ層で Linux を起動し、ゲストからの VFS 編集を検証（`emulator-agent` と同じ準備が必要。CI の `Emulator Boot` と同じ）                                                                            | `PENUMBRA_TINYEMU_DIR=... cargo test --release -p penumbra_wasm --test tinyemu` ほか                                                        |
| `task ipc-codegen`    | `penumbra_ipc` の Cap'n Proto バインディングを `schema/ipc.capnp` から再生成（フレークの nixpkgs の `capnp` を使う。Nix が必要。[ADR-0054](docs/adr/0054-zero-copy-ipc-with-capnp-on-a-shared-ring.md)）   | `nix shell --inputs-from . nixpkgs#capnproto -c cargo run -p penumbra_ipc_codegen`                                                          |
| `task adr-check`      | `Accepted` ADR の改変チェック（`origin/main` 比較）                                                                                                                                                        | `bash .github/scripts/check-adr-immutability.sh origin/main`                                                                                |

### WSL でのビルド・テスト

WSL を使うテスト（`task check`・`task verify`・Miri・KVM を使う実 VM テストなど）は、**ビルド出力を WSL 側のファイルシステムに置いて**実行する。Windows 側（`/mnt/c`）への読み書きは遅く、`target/` が肥大化しやすいため。

```bash
# Windows 側のチェックアウトを WSL から使う場合は、CARGO_TARGET_DIR を必ず指定する
export CARGO_TARGET_DIR="$HOME/penumbra-target"
task verify
```

- リポジトリを WSL 側に clone して作業する場合、`target/` は WSL 側にあるので指定は不要。
- `CARGO_TARGET_DIR` を指定したときの成果物は `target/` ではなくそのディレクトリにある。手順書の `target/...` というパス（ゲストエージェントなど）は読み替える。
- ビルドキャッシュは増え続けるので、大きくなったら `cargo clean` で消す。

### CI / Release Please ワークフロー

- **CI (`.github/workflows/ci.yml`)**: `main` への push および PR 作成時に `Format Check` / `Clippy Lint` / `Test & Build` / `Miri UB Check` の4ジョブを並列実行する。GitHub のブランチ保護でこれらを必須ステータスチェックに設定する。
- **ADR Guard (`.github/workflows/adr-guard.yml`)**: すべての PR（docs のみの変更を含む）で `ADR Immutability` ジョブを実行し、`Accepted` ADR の改変を拒否する（§7）。これも必須ステータスチェックに設定する。`pull_request` トリガーで動作しつつ、`BASE_SHA`（`main`）側の `.github/scripts/check-adr-immutability.sh` を `git show` で一時ファイルへ取り出して実行するため、PR 内でのチェックスクリプト変更はマージ後に初めて有効になる（[ADR-0087](docs/adr/0087-run-adr-guard-on-pull-request-with-base-script.md)）。
- **Emulator (`.github/workflows/emulator.yml`)**: `Emulator Boot (TinyEMU)` ジョブが `task emulator-test` を実行し、エミュレータ層で Linux を起動してゲストからの VFS 編集まで確かめる。ドキュメントだけの変更では手順を飛ばして成功する（ADR-0093）。
- **IPC Codegen (`.github/workflows/ipc-codegen.yml`)**: `penumbra_ipc` の生成物 `src/ipc_capnp.rs` を再生成し、スキーマと食い違えば失敗する（ADR-0054）。スキーマを変えたら `task ipc-codegen` の結果をコミットする。
- **Release Please (`.github/workflows/release-please.yml`)**: `main` へのマージ時に `release-please-config.json` と `.release-please-manifest.json` に従い、Conventional Commits からバージョン判定・`CHANGELOG.md` 更新・Release PR 作成を自動実行する。

---

## 6. AI エージェント作業時のガードレール

- **変更前の確認**: コード修正前に該当領域の設計書（`architecture_docs_part*.md`）・関連する ADR（`docs/adr/`）・既存テストを確認し、設計意図に反する変更を避ける。
- **決定の記録**: 作業中の決定が §7 の作成基準に該当する場合は、必ず ADR を作成する。該当しない場合は、PR の説明でその旨を明記する。
- **スコープ厳守**: 依頼されたタスクに関係のないファイル編集・大規模リフォーマット・依存追加を勝手に行わない。
- **検証の省略禁止**: コード変更後は必ず `task verify`（または少なくとも `task check`）を実行し、結果を根拠として報告する。
- **機密情報の保護**: 秘密鍵・API トークン・本番資格情報をコードやテストフィクスチャにハードコードしない。

---

## 7. Architecture Decision Records（ADR）

以下の **作成基準** に該当する決定を行う場合は、**必ず ADR を作成する**（[ADR-0000](docs/adr/0000-record-architecture-decisions.md)、[ADR-0022](docs/adr/0022-criteria-for-writing-an-adr.md)）。

- **作成基準（いずれか1つに該当すれば必須）**:
  1. **元に戻すコストが大きい**: データ形式・プロトコル・公開 API・永続化方式
  2. **不変条件・セキュリティ境界に関わる**: §0 の不変条件（Capability・Wasm サンドボックス・状態の純粋性・Dual Projection・承認フロー）
  3. **依存関係を追加・置換・削除する**
  4. **設計書（`architecture_docs_part*.md`）から逸脱する、または設計書にない方式を選ぶ**
  5. **開発フロー・CI の必須条件を変える**: ブランチ保護・必須チェック・リリース方式・開発者向けツール
  6. **有力な代替案を退ける**: 却下理由を残す価値がある
- **作成不要**: バグ修正、既存の決定の範囲内でのリファクタリング、テスト追加、決定済み内容に設計書・README を合わせる更新、命名・フォーマット・局所的な実装の選択。
- **迷ったとき**: 「半年後に来た人が『なぜこうなっている？』と疑問に思い、その答えがコードや PR から自明でない」なら作成する。

- **配置と命名**: `docs/adr/NNNN-kebab-case-title.md`（4桁ゼロ埋めの連番）。[`docs/adr/template.md`](docs/adr/template.md) をコピーして作成し、[`docs/adr/README.md`](docs/adr/README.md) の一覧に追記する。
  - CI（ADR Guard）は、番号の重複・タイトル（`# ADR-NNNN:`）とファイル名の番号の不一致・一覧への記載漏れ・ファイルと一覧の Status 不一致を検出する（[ADR-0027](docs/adr/0027-adr-numbering-and-index-consistency-checks.md)）。並行 PR と番号が衝突した場合は、後からマージする側が次の空き番号に振り直し、参照箇所も更新する。Status を変更したら一覧の Status も同じ PR で更新する。
- **言語**: ADR は **英語** で記述する。
- **構成**: 以下の4項目を **簡潔に** まとめる。
  - **Status**（ステータス）: `Proposed` / `Accepted` / `Deprecated` / `Superseded by ADR-XXXX`
  - **Context**（背景）: なぜ今その決定が必要か
  - **Decision**（決定事項）: 何を決めたか（主な却下案とその理由を含む）
  - **Consequences**（影響/結果）: 良い影響・悪い影響・残課題
- **タイミング**: ADR は、その決定を実装・反映する PR と **同じ PR** に含める。決定のみを先に合意する場合は `docs/` ブランチで `Proposed` として提出する。
- **不変性（CI で強制）**: `Accepted` の ADR は編集・削除・リネームしない。決定を変更する場合は新しい ADR を作成し、旧 ADR は Status 行のみを `Superseded by ADR-XXXX` または `Deprecated` に更新する。これは CI の `ADR Guard / ADR Immutability` ジョブ（[ADR-0087](docs/adr/0087-run-adr-guard-on-pull-request-with-base-script.md)）で自動検証され、違反する PR はマージできない。
  - 誤字・リンク切れの修正に限り、PR に **`adr-amend` ラベル** を付けると `Accepted` ADR の本文編集が許可される（警告として記録される）。削除・リネームはラベルがあっても不可。
  - ローカルでは `task adr-check` で同じ検証を実行できる。
- **設計書との関係**: `architecture_docs_part*.md` は目標設計の記述、ADR は個々の判断とその理由・設計書からの逸脱の記録とする。ADR が設計書と食い違う場合は、設計書の更新も同じ PR で行う。
