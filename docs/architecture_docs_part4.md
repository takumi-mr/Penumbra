## Part 4 / 4：統合Rustプロジェクト構成と5段階の実現ロードマップ

---

## 11. 統合Rustプロジェクト構成と依存関係（Reference Implementation）

ここまでに設計した全サブシステム（Capability検証・`OsCoreStore`・自動リベース・`Wasmtime`サンドボックス・`wgpu`コンポジタ・`Taffy`レイアウト・並列`Computed`評価）を単一のビルド可能なRustワークスペースとして統合した標準ディレクトリ構成である。

### 11.1 ディレクトリ構成

```text
ai-native-os/
├── Cargo.toml                      # ワークスペース定義
├── crates/
│   ├── core/                       # 純粋コア（tokio・I/O・描画系への依存を CI で禁止、ADR-0030）
│   │   ├── penumbra_capability/    # CapabilityToken(Macaroon), SideEffectLevel, CapabilityManifest
│   │   ├── penumbra_core/          # StateDomain, HLC, StateDiff, ShadowBranch, Snapshot, RiskPolicy
│   │   ├── penumbra_sys_abi/       # 安全な OS システム ABI（no_std + alloc。MemoryHal・IpcHal・TaskHal・DeviceHal・CapHandle、ADR-0047 / ADR-0055）
│   │   └── penumbra_ui_macros/     # Procedural Macro (#[ui_component])
│   │       ├── Cargo.toml              # syn, quote, proc-macro2
│   │       └── src/
│   │           ├── lib.rs              # マクロエントリポイント
│   │           ├── parser.rs           # 宣言的DSL -> ComponentIR パース
│   │           ├── analyze.rs          # 依存グラフ解析・循環参照検出・Guard抽出
│   │           ├── codegen_state.rs    # 不変State / Transition / Rayon並列Computed生成
│   │           ├── codegen_mcp.rs      # JSON Schema & Guard連動動的MCPツール生成
│   │           └── codegen_wgpu.rs     # 差分ハイライト付きScene IRビルダー生成
│   │
│   ├── runtime/penumbra_store/     # 単一イベントループ(OsCoreStore), Envelope, EffectExecutor, 自動リベース, Tokio Effect委譲, Rayon並列評価・MCPロックフリー読取(workers)
│   ├── domains/penumbra_vfs/       # VFS CoW オーバーレイ（VfsDomain）、3方向マージ（Tree-sitter の AST 意味単位・行単位、ADR-0058）
│   ├── domains/penumbra_demo/      # リファレンスドメイン（WorkspaceDomain）
│   ├── net/penumbra_net/           # Semantic L7 Gateway（TLS終端, gRPC/HTTPメソッド・引数単位のCapability検証, .proto→MCP）。M4 で quinn(QUIC) + tonic(gRPC) の双方向ActionDelta同期（net_sync）を追加予定
│   ├── net/penumbra_sync/          # エッジ・クラウド間 StateSyncService（quinn の 3 ストリーム、Protobuf、証明書ピン留めの相互 TLS、ADR-0045）
│   ├── net/penumbra_transport/     # トランスポートの Capability（StreamNetwork・QUIC 用 DatagramNetwork）とプロセス内 MemoryNetwork（ADR-0050）
│   ├── ipc/penumbra_ipc/           # 共有メモリのリング上のゼロコピー IPC（Cap'n Proto のメッセージをスロットのまま読む、ADR-0054）
│   ├── ipc/penumbra_ipc_codegen/   # schema/ipc.capnp から生成コードを作る開発ツール（task ipc-codegen）
│   ├── console/penumbra_console/   # ループバック限定の承認コンソール
│   ├── ui/penumbra_scene/          # Taffy Retained Tree, Flexbox解決, ヒットテスト逆変換 (layout_engine), Main/Shadow差分抽出・QuadInstance・Secure Chrome強制注入 (scene_ir)
│   ├── ui/penumbra_compositor/     # wgpu HAL初期化, 120Hz Dirty-Rect描画ループ (gpu_compositor), 確定UI・AI差分ハッチング・カーネル保護枠シェーダ (compositor.wgsl), frame_snapshot
│   ├── ui/penumbra_shell/          # OS シェル（ミニアプリ）。winit ウィンドウ、または DRM/KMS 全画面＋物理入力（ADR-0042）
│   ├── hal/penumbra_hal/           # 最小 HAL：承認署名デバイス（ADR-0041）、DRM/KMS 出力・evdev 物理入力（ADR-0042 / ADR-0056）、sys_abi のホスト実装（デバイスの Capability を含む）
│   ├── hal/penumbra_hal_net/       # ホストのネットワーク（tokio TCP・QUIC 用 UDP）。プラットフォームのクレート（ADR-0050）
│   ├── platform/penumbra_lockdown/ # ホストシステムコール封鎖：Landlock・seccomp-bpf（ADR-0040）
│   ├── sandbox/penumbra_wasm/      # Wasmtime AOTエンジン, Capability注入ホスト関数, Fuel制限, Component Model（wit/penumbra-os.wit）
│   └── mcp/penumbra_mcp/           # JSON-RPC 2.0 MCP ルーター, 動的ツールフィルタリング
│
├── flake.nix / os/kernel/         # PID 1 イメージ（最小カーネル＋initramfs）と QEMU 起動検証（ADR-0046）
└── bins/penumbrad/                 # 統合バイナリ（ブートシーケンス: Store / Compositor / Wasm / MCP / 承認コンソール起動）と統合テスト

```

### 11.2 主要クレート依存関係（各クレートの `Cargo.toml`）

| クレート              | 用途・役割                                                                                                                                                                                                                         |
| --------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| **`tokio`**           | 統一MPSCイベントキュー、非同期 `Effect` ワーカープール、タイマー・キャンセルトークン制御                                                                                                                                           |
| **`rayon`**           | 依存関係のない `Computed`（派生状態）ノードのワークスティーリング型マルチコア並列評価                                                                                                                                              |
| **`arc-swap`**        | `OsCoreStore` から `wgpu` コンポジタおよびMCPルーターへのロックフリー・ゼロコピー状態公開                                                                                                                                          |
| **`imbl`**            | 構造共有（Structural Sharing）による $O(1)$ での `ShadowBranch` フォークを実現する永続データ構造（`im` から移行、[ADR-0015](adr/0015-replace-im-with-imbl.md)）                                                                    |
| **`wasmtime`**        | AOTコンパイル、ガードページ境界チェック、Fuel（CPU命令数上限）制限を備えたWasm隔離実行基盤                                                                                                                                         |
| **`wgpu`**            | Vulkan / Metal / DX12 / Headless を抽象化するグラフィックスHAL。インスタンスバッファは `unsafe` を使わない安全なバイトエンコーダで転送し、`bytemuck` は採用しない（[ADR-0019](adr/0019-scene-ir-builder-with-spoof-rejection.md)） |
| **`taffy`**           | Retained Tree ベースの高速 Flexbox / Grid レイアウト計算エンジン                                                                                                                                                                   |
| **`quinn` / `prost`** | ユーザー空間 QUIC トランスポートと Protobuf メッセージによる双方向差分ストリーミング（`tonic` は QUIC 非対応のため不採用、ADR-0045）                                                                                               |

---

## 12. 実現に向けた5段階の実装マイルストーン

OS開発において最もリスクが高い「初期段階でのブートローダ・ドライバ自作による停滞」を回避するため、**既存の安定したLinuxカーネルを下回りのHALとして借りてユーザー空間ランタイムとコンポジタを先に完成させ、実機ブート（PID 1化）を経て最後にマイクロカーネルへ置換する**アプローチをとる。

### Milestone 1：ヘッドレスMCPコア＆Wasmサンドボックスの確立

- **基盤：** 既存OS（macOS / Linux）上の通常プロセス（CLI / ヘッドレス）。
- **達成ゴール：**
- `OsCoreStore` の単一イベントループ、`ShadowBranch` のフォークと自動リベース、`CapabilityToken` 検証を単体で完全動作させる。
- `Wasmtime`（および Component Model / WIT）を組み込み、外部LLMクライアントからMCP経由で操作した際、「AIの操作が `ShadowBranch` に隔離され、CLIで承認すると `Effect` が発火する」一連のループを成立させる。

### Milestone 2：宣言的UIフレームワークと `wgpu` コンポジタの統合

- **基盤：** 既存OS上のウィンドウアプリ（`wgpu` + `winit`）。
- **達成ゴール：**
- `#[ui_component]` Procedural Macro を完成させ、単一の宣言的定義から `wgpu` 描画ツリーとMCPツールスキーマを同時生成する。
- `Taffy` レイアウトエンジンと `wgpu` コンポジタを接続し、確定UI・AIの緑色ハッチング差分・カーネル管理下の `Secure Chrome`（承認枠）を120fpsで合成描画する実用ミニアプリを構築する。

### Milestone 3：最小Linuxカーネル上の「専用OSシェル（PID 1 コンポジタ化）」

- **基盤：** 最小構成のLinuxカーネル（Nix flake で tinyconfig ベースのカーネルと initramfs を生成し QEMU で起動検証、ADR-0046）＋ DRM/KMS 出力（`wgpu` のオフスクリーン描画を KMS ダムバッファへ転送してページフリップ。`unsafe` なしで DRM に直接描画する手段が `wgpu` にないため、ADR-0042）＋ evdev（純 Rust）による物理入力（ADR-0056。当初の libinput から移行し、表示・入力はデバイスの Capability として扱う）。
- **達成ゴール：**
- 従来のデスクトップ環境（X11 / Wayland WM）を排除し、マシン起動直後に自作の `wgpu` コンポジタと `OsCoreStore` を `init` プロセス（PID 1）として起動する。
- システムコールを `seccomp-bpf` と `Landlock` で厳格に封鎖し、すべてのアプリをWasmサンドボックスとSemantic L7ゲートウェイ経由でのみ動作させることで、実機ブート可能な「AIネイティブOS」を成立させる。

### Milestone 4：分散同期（QUIC/gRPC）とクラウドオフロードの実装

- **基盤：** ローカル実機（エッジ） ＋ クラウド上の同一ランタイムノード。
- **達成ゴール：**
- `quinn`（QUIC）と Protobuf による `ActionDelta` 双方向ストリーミング同期（ADR-0044 / ADR-0045）と、HLC（Hybrid Logical Clock）ベースの競合解決を実装する。
- バッテリー残量やRTTに応じて重い `Computed` や大規模LLM推論・Wasmツールをクラウドへ自動オフロードし、ローカル端末の TPM / Secure Enclave 署名で不可逆操作を最終承認する仕組みを完成させる。

### Milestone 5：カーネルのマイクロカーネル化（POSIX完全廃止・純化）

- **基盤：** seL4 / Fuchsia (Zircon) / あるいは Rust製独自マイクロカーネル（UEFIブート＋DMAリングバッファのみ提供）。
- **達成ゴール：**
- 上位のすべてのアプリ・UI・ネットワークスタックがすでに「不変State・Wasm・Capability・L7 RPC」に統一されPOSIX依存がゼロになっているため、下回りのLinuxカーネルを純粋なCapabilityマイクロカーネルへ差し替える。これにより、攻撃面を極限まで削ぎ落とした純粋なAIネイティブOSが完成する。
- **差し替え境界（ADR-0047）：** glibc は移植しない。上位層と OS の間に、Capability ハンドル指向で `unsafe` を含まない薄いシステム ABI（`penumbra_sys_abi`：メモリ・IPC・タスク同期と時刻・デバイス委譲と署名・乱数の 4 領域、19 メソッド。共有メモリの作成とハンドルの破棄を加えた詳細は ADR-0055）を置き、Milestone 3〜4 は `penumbra_hal`（Linux バックエンド）、Milestone 5 は `penumbra_hal_microkernel` がこれを実装する。`OsCoreStore` などはトレイトを直接受け取らず、メモリ・スレッドは Rust `std` のターゲット移植（PAL）・Wasmtime のカスタムプラットフォーム・mio の代替がこの ABI の上に載る。OS のバインディングクレートへの直接依存はプラットフォームのクレートだけに許し、CI で検証する。wgpu をそのまま使うには新カーネル上の Vulkan ドライバが必要で、これは未解決の課題として扱う。

---

_(全4パート完結)_
