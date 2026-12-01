## Part 3 / 4：Wasmサンドボックス隔離・GPUコンポジタ・ネットワーク＆分散同期

---

## 8. Wasmtime サンドボックスによる実行隔離

AIが生成したコードや外部ツール・プラグインは、すべてホストOSから完全に隔離された WebAssembly（`wasmtime`）インスタンス内で実行される。

### 8.1 実行性能とオーバーヘッド最適化

- **AOT（事前コンパイル）＋ スナップショット起動：**
  共有された `wasmtime::Engine` でモジュールをネイティブ機械語へAOTコンパイルし、初期化済みメモリイメージからCopy-on-Writeで数マイクロ秒単位のインスタンス化を行う。純粋計算処理はネイティブ機械語の75〜95%の速度で動作する。
- **決定論的リソース制限（Fuel消費）：**
  `Config::consume_fuel(true)` と `Store::set_fuel(...)` を強制し、AIが無限ループを含むコードを生成してもCPU命令上限に達した瞬間にトラップ（強制終了）させ、ホストOSへのDoS攻撃を遮断する。
- **重い処理のハイブリッド委譲：**
  暗号化・メディア処理・ASTパース等の高負荷かつ信頼済みの処理はホスト側（ネイティブRust）のホスト関数として公開し、サンドボックス境界の往復を最小限に抑える。

### 8.2 Object-Capability 注入（Ambient Authority の排除）

- **ホスト側コンテキストへの封じ込め：**
  ゲスト（Wasm）の線形メモリには `CapabilityToken` の文字列や秘密鍵を一切渡さない。トークンはホスト側の `Store<WasmHostState>` 内部に不透明なハンドルとしてバインドされる。
- **ホスト関数ゲートウェイ：**
  ゲストが `os_mcp.dispatch_action(ptr, len)` を呼び出すと、ホスト関数が境界チェック付きで線形メモリからコマンドを読み出し、ホスト側に封じ込められた `bound_token` を自動付与して `OsCoreStore` へ送信する。ゲストによるトークン偽造・改ざん・外部漏洩は構造的に不可能である。

---

## 9. グラフィックスHAL・レイアウト・`wgpu` コンポジタ設計

### 9.1 グラフィックスAPIの抽象化（2段構えのHAL）

Vulkan / Metal / DirectX 12 / ヘッドレス環境の違いを吸収し、AIスプーフィング（偽UI攻撃）を防ぐため、描画層を以下の2層で抽象化する。

```text
[ ViewNodeIR (宣言的レイアウトツリー) ]
   │  ※ 変更ノードのみ Dirty 更新 (Retained Tree)
   ▼
[ Stage 1: Taffy Layout Engine ] ──▶ Flexbox / Grid 制約解決・絶対座標算出
   │
   ▼
[ Stage 2: Scene IR 平坦化 (DFS) ] ──▶ スクリーン座標 -> NDC座標変換 + Zレイヤーバケット分割
   │
   ▼
[ Stage 3: Graphics HAL (wgpu) ] ────▶ Vulkan / Metal / DX12 / Software (Headless)

```

### 9.2 3レイヤー一括合成（Instanced Rendering）と `Secure Chrome`

`wgpu` コンポジタは `ArcSwap` から取得した `Main` と `ShadowBranch` の差分を検出し、1回の `Instanced Draw Call` で以下の3レイヤーを合成描画する。

1. **Layer 0（`layer_tag = 0`）：確定状態（Main UI）** — 人間が確定させた通常のUI要素。
2. **Layer 1（`layer_tag = 1`）：AIプレビュー差分（Shadow Diff）** — `ShadowBranch` で追加・変更された要素の同一座標に重畳される半透明ハイライト（WGSLフラグメントシェーダでハッチング模様を合成し視覚的に区別）。
3. **Layer 2（`layer_tag = 2`）：カーネル管理下セキュア枠（Secure Chrome）** — 不可逆操作（`Irreversible Effect`）の承認待ち時に、画面外周の警告フレームと承認ダイアログを**配列の最後尾（Zオーダー最前面）へコンポジタ自身が強制挿入**する。一般アプリやWasmツールはこのレイヤーを覆い隠したり偽装したりできない。

### 9.3 レガシーGUIアプリとの共存（3段階フォールバック）

1. **ネイティブSemanticアプリ（最優先）：** 宣言的UIフレームワークから直接MCP公開。
2. **アクセシビリティツリー自動ブリッジ：** 既存GUIアプリの Accessibility API（AT-SPI / UI Automation）をコンポジタがMCPリソースへ自動変換。
3. **コンポジタ直結VLMサンドボックス（最終手段）：** 独自描画アプリに限り、Capabilityで許可された特定ウィンドウのGPUテクスチャ（`DMA-BUF` / `IOSurface`）のみをローカル軽量視覚モデル（VLM）へ渡して仮想入力を注入する。

---

## 10. カーネルバイパス・ネットワーク＆分散オフロード設計

### 10.1 ユーザー空間TCP/QUICスタックと Semantic L7 Gateway

既存のモノリシックカーネル内ネットワーク処理（L4生ソケット）を廃止し、通信層を3層に分離する。

- **第1層（Kernel HAL & NIC DMA）：** カーネルはNICの受信リングバッファをユーザー空間へマッピングするのみ。
- **第2層（User-Space TCP/IP & QUIC スタック）：** メモリ安全なRust製スタック（`smoltcp` / `quinn`）が共有メモリ上でゼロコピーパケット処理を行う。
- **第3層（Semantic L7 Gateway）：** TLS終端およびgRPC（Protobuf）・HTTPの解釈を行い、**RPCメソッド単位・引数上限単位でCapability検証**を実施する。外部gRPCサービスの `.proto` 定義からはMCPツールスキーマを自動生成する。

### 10.2 エッジ・クラウド間の低遅延差分同期と計算オフロード

ローカル端末（エッジ）とクラウド上のAIネイティブOSノードは、QUICの多重化ストリーム上の双方向ストリーミング（`StateSyncService`）で結合される。メッセージは Protobuf を gRPC と同じ長さ接頭辞で区切り、QUIC の双方向ストリームに直接載せる（`tonic` は QUIC 上で動作しないため。ADR-0045）。ノード間は証明書ピン留めの相互 TLS 1.3 で認証し、Main を変更できるのはエッジのみとする（エッジ主導の複製、ADR-0044）。

- **決定論的 `ActionDelta` 同期：** 巨大な状態全体ではなく、Hybrid Logical Clock（HLC）付きの純粋 `Action` ログ（数十バイト）と永続データ構造の Merkle ハッシュ差分のみを送受信する。
- **ホールドオフ・ブロッキングの排除：** 人間のUI操作・承認コマンド（Stream 0）、AIの `ShadowBranch` 差分（Stream 1）、バルクデータ（Stream 2）を別ストリームに分離し、モバイル回線切替時も QUIC Connection Migration で無瞬断維持する。
- **透明な処理オフロードとハードウェア署名承認：**
  バッテリー残量・通信RTT・計算コストに基づき、重い `Computed`、大規模LLM推論、重厚な `Effect` を縮小委譲（Attenuate）したCapabilityトークン付きでクラウドへ自動オフロードする。不可逆操作のコミットには、ローカル端末のセキュアチップ（TPM / Secure Enclave）による生体認証署名（`hardware_attestation`）を必須とし、クラウド側が侵害されても物理承認なしに副作用が実行されるのを防ぐ。

---

_(Part 4 / 4 へ続く：統合Rustプロジェクト構成・依存関係・および5段階の実現ロードマップ)_
