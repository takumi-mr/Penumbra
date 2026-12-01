//! Wasm Component Model（WIT `penumbra:os/agent`）ゲスト実行の統合テスト（ADR-0025）。
//! Cranelift JIT / tokio ランタイムを使用するため Miri では実行しない。
//!
//! ゲスト Component は WAT で手書きする。構成は次のとおり。
//! - `$Libc`: 線形メモリと Canonical ABI 用のバンプアロケータ `realloc`
//! - `$Main`: `GuestBuilder` が生成するゲスト本体（`run`）
//!
//! メモリ配置: 0..1024 = 文字列定数 / 1024 = `dispatch-action` の戻り領域（16B）/
//! 1040 = `read-state` の戻り領域（8B）/ 1056 = `run` の戻り領域（12B）/ 8192.. = ヒープ

use penumbra_capability::CapabilityToken;
use penumbra_capability::{CapabilityAuthority, CapabilityManifest, Caveat, SideEffectLevel};
use penumbra_core::runtime_model::{BranchId, BranchStatus};
use penumbra_demo::WorkspaceDomain;
use penumbra_store::{OsCoreStore, StoreHandle};
use penumbra_wasm::sandbox::{
    HOST_RC_CAPABILITY_DENIED, HOST_RC_GUARD_FAILED, HOST_RC_INTERNAL_ERROR, HOST_RC_PARSE_ERROR,
    WasmSandboxEngine, WasmSandboxError,
};
use penumbra_wasm::{ComponentRunConfig, ComponentRunReport};
use std::fmt::Write as _;
use std::sync::Arc;
use tokio::task::JoinHandle;

const RET_DISPATCH: u32 = 1024;
const RET_RUN: u32 = 1056;
const DATA_LIMIT: u32 = 1024;

fn wat_escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

/// テストシナリオごとのゲスト本体（`run`）を組み立てるビルダー。
struct GuestBuilder {
    data: Vec<(u32, String)>,
    next_offset: u32,
    body: String,
    realloc_body: &'static str,
}

impl GuestBuilder {
    fn new() -> Self {
        Self {
            data: Vec::new(),
            next_offset: 0,
            body: String::new(),
            realloc_body: BUMP_REALLOC,
        }
    }

    /// `realloc` が線形メモリ外のポインタを返す悪意あるゲストにする。
    fn with_malicious_realloc(mut self) -> Self {
        self.realloc_body = "(i32.const -16)";
        self
    }

    fn literal(&mut self, s: &str) -> (u32, usize) {
        let offset = self.next_offset;
        let len = s.len();
        self.next_offset += (len as u32).next_multiple_of(8);
        assert!(self.next_offset <= DATA_LIMIT, "guest data region overflow");
        self.data.push((offset, s.to_string()));
        (offset, len)
    }

    fn emit_dispatch(&mut self, tool: &str, args_json: &str) {
        let (tp, tl) = self.literal(tool);
        let (ap, al) = self.literal(args_json);
        let _ = writeln!(
            self.body,
            "(call $dispatch (i32.const {tp}) (i32.const {tl}) (i32.const {ap}) (i32.const {al}) (i32.const {RET_DISPATCH}))"
        );
    }

    fn emit_fail(&mut self, reason: &str) -> String {
        let (p, l) = self.literal(reason);
        format!("(return (call $err (i32.const {p}) (i32.const {l})))")
    }

    /// 成功を要求し、`awaiting-approval` が期待値と一致しなければ `err` で終了する。
    /// ホストのエラーメッセージはそのまま `run` の `err` として返す。
    fn dispatch_ok(mut self, tool: &str, args_json: &str, expect_awaiting: bool) -> Self {
        self.emit_dispatch(tool, args_json);
        let mismatch = self.emit_fail(&format!("unexpected awaiting-approval for {tool}"));
        let _ = writeln!(
            self.body,
            "(if (i32.load8_u (i32.const {RET_DISPATCH})) (then (return (call $err (i32.load (i32.const {p})) (i32.load (i32.const {l}))))))\n\
             (if (i32.ne (i32.load8_u (i32.const {b})) (i32.const {e})) (then {mismatch}))",
            p = RET_DISPATCH + 8,
            l = RET_DISPATCH + 12,
            b = RET_DISPATCH + 4,
            e = i32::from(expect_awaiting),
        );
        self
    }

    /// 失敗とエラーコードの一致を要求する。
    fn dispatch_err(mut self, tool: &str, args_json: &str, expected_code: i32) -> Self {
        self.emit_dispatch(tool, args_json);
        let not_err = self.emit_fail(&format!("expected error from {tool}"));
        let wrong_code = self.emit_fail(&format!("expected code {expected_code} from {tool}"));
        let _ = writeln!(
            self.body,
            "(if (i32.eqz (i32.load8_u (i32.const {RET_DISPATCH}))) (then {not_err}))\n\
             (if (i32.ne (i32.load (i32.const {c})) (i32.const {expected_code})) (then {wrong_code}))",
            c = RET_DISPATCH + 4,
        );
        self
    }

    /// `read-state` の結果をそのまま `err(state)` として返す（テストで状態 JSON を観測するため）。
    fn return_state_as_err(mut self) -> Self {
        self.body.push_str(
            "(call $read_state (i32.const 1040))\n\
             (return (call $err (i32.load (i32.const 1040)) (i32.load (i32.const 1044))))\n",
        );
        self
    }

    fn infinite_loop(mut self) -> Self {
        self.body.push_str("(loop $spin (br $spin))\n");
        self
    }

    fn build(&self) -> String {
        let mut data = String::new();
        for (off, s) in &self.data {
            let _ = writeln!(data, "(data (i32.const {off}) \"{}\")", wat_escape(s));
        }
        format!(
            r#"
(component
  (import "penumbra:os/mcp@0.1.0" (instance $mcp
    (export "dispatch-action" (func (param "tool" string) (param "args-json" string)
      (result (result (tuple bool string) (error (tuple s32 string))))))
    (export "read-state" (func (result string)))
  ))

  (core module $Libc
    (memory (export "memory") 1)
    (global $heap (mut i32) (i32.const 8192))
    (func (export "realloc") (param $old i32) (param $old_size i32) (param $align i32) (param $size i32) (result i32)
      {realloc}))
  (core instance $libc (instantiate $Libc))

  (core func $dispatch_lowered (canon lower (func $mcp "dispatch-action")
    (memory (core memory $libc "memory")) (realloc (core func $libc "realloc"))))
  (core func $read_state_lowered (canon lower (func $mcp "read-state")
    (memory (core memory $libc "memory")) (realloc (core func $libc "realloc"))))

  (core module $Main
    (import "env" "memory" (memory 1))
    (import "mcp" "dispatch-action" (func $dispatch (param i32 i32 i32 i32 i32)))
    (import "mcp" "read-state" (func $read_state (param i32)))
    {data}
    (func $ok (result i32)
      (i32.store8 (i32.const {RET_RUN}) (i32.const 0))
      (i32.const {RET_RUN}))
    (func $err (param $ptr i32) (param $len i32) (result i32)
      (i32.store8 (i32.const {RET_RUN}) (i32.const 1))
      (i32.store (i32.const {ret_ptr}) (local.get $ptr))
      (i32.store (i32.const {ret_len}) (local.get $len))
      (i32.const {RET_RUN}))
    (func (export "run") (result i32)
      {body}
      (call $ok)))
  (core instance $main (instantiate $Main
    (with "env" (instance (export "memory" (memory $libc "memory"))))
    (with "mcp" (instance
      (export "dispatch-action" (func $dispatch_lowered))
      (export "read-state" (func $read_state_lowered))))))

  (func (export "run") (result (result (error string)))
    (canon lift (core func $main "run") (memory (core memory $libc "memory"))))
)
"#,
            realloc = self.realloc_body,
            body = self.body,
            ret_ptr = RET_RUN + 4,
            ret_len = RET_RUN + 8,
        )
    }
}

/// アライメント付きバンプアロケータ（解放はしない）。
const BUMP_REALLOC: &str = r"
      (local $ptr i32)
      (local.set $ptr
        (i32.and
          (i32.add (global.get $heap) (i32.sub (local.get $align) (i32.const 1)))
          (i32.xor (i32.sub (local.get $align) (i32.const 1)) (i32.const -1))))
      (global.set $heap (i32.add (local.get $ptr) (local.get $size)))
      (local.get $ptr)";

const SET_NOTE: &str = "workspace.set_release_note";
const PUBLISH: &str = "workspace.publish_release";
const NOTE_ARGS: &str = r#"{"note":"from-component"}"#;
const PUBLISH_ARGS: &str = r#"{"version":"4.0.0","target_endpoint":"https://edge"}"#;

fn manifest(subject: &str) -> CapabilityManifest {
    CapabilityManifest {
        task_name: "Component Test".to_string(),
        justification: "exercise the WIT agent world".to_string(),
        requested_subject: subject.to_string(),
        requested_actions: ["*"].into_iter().map(String::from).collect(),
        resource_prefix: "/workspace".to_string(),
        max_side_effect: SideEffectLevel::Irreversible,
        ttl_ms: 60_000,
        max_effect_budget: 50,
    }
}

struct Harness {
    sandbox: WasmSandboxEngine,
    store: StoreHandle<WorkspaceDomain>,
    handle: JoinHandle<()>,
    token: CapabilityToken,
}

impl Harness {
    fn boot() -> Self {
        let auth = Arc::new(CapabilityAuthority::new_ephemeral(
            "kernel",
            penumbra_hal::env::system(),
        ));
        let (store, handle) = OsCoreStore::<WorkspaceDomain>::spawn(auth.clone(), 1, 16);
        Self {
            sandbox: WasmSandboxEngine::new().expect("engine"),
            store,
            handle,
            token: auth.approve_manifest(&manifest("component-bot")),
        }
    }

    async fn run_with(
        &self,
        guest: &GuestBuilder,
        token: CapabilityToken,
        initial_branch: Option<BranchId>,
        fuel_limit: u64,
    ) -> Result<ComponentRunReport, WasmSandboxError> {
        let component = self
            .sandbox
            .compile_component(guest.build().as_bytes())
            .expect("test component must compile");
        self.sandbox
            .run_component_guest(
                component,
                ComponentRunConfig {
                    fuel_limit,
                    agent_id: "component-bot".to_string(),
                    bound_token: token,
                    initial_branch,
                },
                self.store.clone(),
            )
            .await
    }

    async fn run(&self, guest: &GuestBuilder) -> ComponentRunReport {
        self.run_with(guest, self.token.clone(), None, 1_000_000)
            .await
            .expect("component run must not trap")
    }

    async fn shutdown(self) {
        self.store.shutdown().await;
        let _ = self.handle.await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[cfg_attr(
    miri,
    ignore = "requires Cranelift JIT/Wasmtime unsupported under Miri"
)]
async fn component_guest_isolates_reversible_and_freezes_irreversible() {
    let h = Harness::boot();
    let guest = GuestBuilder::new()
        .dispatch_ok(SET_NOTE, NOTE_ARGS, false)
        .dispatch_ok(PUBLISH, PUBLISH_ARGS, true);

    let report = h.run(&guest).await;
    assert_eq!(report.guest_result, Ok(()));
    assert_eq!(report.dispatched_count, 2);
    assert!(report.fuel_consumed > 0);
    let branch_id = report.active_branch.expect("branch must be tracked");
    assert!(
        report
            .last_outcome_json
            .expect("outcome")
            .get("AwaitingApproval")
            .is_some()
    );

    // Main は無傷で、ShadowBranch は承認待ちで凍結されている
    let snap = h.store.snapshot();
    assert_eq!(snap.main_state.release_note, "");
    let branch = snap.shadow_branches.get(&branch_id).expect("branch");
    assert_eq!(branch.status, BranchStatus::AwaitingApproval);
    assert_eq!(branch.draft_state.release_note, "from-component");

    h.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[cfg_attr(
    miri,
    ignore = "requires Cranelift JIT/Wasmtime unsupported under Miri"
)]
async fn component_read_state_returns_shadow_draft_after_dispatch() {
    let h = Harness::boot();
    let guest = GuestBuilder::new()
        .dispatch_ok(SET_NOTE, NOTE_ARGS, false)
        .return_state_as_err();

    let report = h.run(&guest).await;
    let state_json = report.guest_result.expect_err("guest returns state as err");
    let state: serde_json::Value = serde_json::from_str(&state_json).expect("state is JSON");
    assert_eq!(state["state"]["release_note"], "from-component");
    assert!(state["branch_id"].is_string());

    // ブランチ無しなら Main を返す
    let report = h.run(&GuestBuilder::new().return_state_as_err()).await;
    let state: serde_json::Value =
        serde_json::from_str(&report.guest_result.expect_err("state")).expect("JSON");
    assert_eq!(state["state"]["release_note"], "");
    assert!(state.get("branch_id").is_none());

    h.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[cfg_attr(
    miri,
    ignore = "requires Cranelift JIT/Wasmtime unsupported under Miri"
)]
async fn component_errors_map_to_host_codes() {
    let h = Harness::boot();

    // パースエラー（未知ツール・不正 JSON）はディスパッチされない
    let report = h
        .run(
            &GuestBuilder::new()
                .dispatch_err("workspace.unknown", "{}", HOST_RC_PARSE_ERROR)
                .dispatch_err(SET_NOTE, "{not json", HOST_RC_PARSE_ERROR)
                .dispatch_err(SET_NOTE, "", HOST_RC_PARSE_ERROR),
        )
        .await;
    assert_eq!(report.guest_result, Ok(()));
    assert_eq!(report.dispatched_count, 0);

    // guard 違反
    let report = h
        .run(&GuestBuilder::new().dispatch_err(
            "workspace.toggle_task",
            r#"{"id":"T-missing","completed":true}"#,
            HOST_RC_GUARD_FAILED,
        ))
        .await;
    assert_eq!(report.guest_result, Ok(()));
    assert_eq!(report.dispatched_count, 1);

    // Reversible までに縮小されたトークンでは Irreversible が Capability 拒否される
    let restricted = h
        .token
        .attenuate(Caveat::MaxSideEffect(SideEffectLevel::Reversible))
        .expect("attenuate");
    let report = h
        .run_with(
            &GuestBuilder::new()
                .dispatch_ok(SET_NOTE, NOTE_ARGS, false)
                .dispatch_err(PUBLISH, PUBLISH_ARGS, HOST_RC_CAPABILITY_DENIED),
            restricted,
            None,
            1_000_000,
        )
        .await
        .expect("run");
    assert_eq!(report.guest_result, Ok(()));

    // 存在しないブランチからの開始は内部エラー
    let report = h
        .run_with(
            &GuestBuilder::new().dispatch_err(SET_NOTE, NOTE_ARGS, HOST_RC_INTERNAL_ERROR),
            h.token.clone(),
            Some(BranchId::random(&penumbra_hal::env::OsEntropy)),
            1_000_000,
        )
        .await
        .expect("run");
    assert_eq!(report.guest_result, Ok(()));

    // ホストのエラーメッセージはゲストへ文字列として渡る
    let report = h
        .run(&GuestBuilder::new().dispatch_ok("workspace.unknown", "{}", false))
        .await;
    let message = report.guest_result.expect_err("host error propagated");
    assert!(message.contains("unknown workspace tool"), "{message}");

    assert_eq!(h.store.snapshot().main_state.release_note, "");
    h.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[cfg_attr(
    miri,
    ignore = "requires Cranelift JIT/Wasmtime unsupported under Miri"
)]
async fn component_fuel_exhaustion_and_malicious_realloc_trap_safely() {
    let h = Harness::boot();

    let err = h
        .run_with(
            &GuestBuilder::new().infinite_loop(),
            h.token.clone(),
            None,
            5_000,
        )
        .await
        .expect_err("infinite loop must trap");
    assert!(
        matches!(err, WasmSandboxError::OutOfFuel { fuel_limit: 5_000 }),
        "{err}"
    );

    // realloc が範囲外ポインタを返しても、ホストは Canonical ABI の境界検査でトラップさせる
    let err = h
        .run_with(
            &GuestBuilder::new()
                .with_malicious_realloc()
                .return_state_as_err(),
            h.token.clone(),
            None,
            1_000_000,
        )
        .await
        .expect_err("out-of-bounds realloc must trap");
    assert!(matches!(err, WasmSandboxError::Trap(_)), "{err}");

    // ホストとストアは引き続き正常に動作する
    let report = h
        .run(&GuestBuilder::new().dispatch_ok(SET_NOTE, NOTE_ARGS, false))
        .await;
    assert_eq!(report.guest_result, Ok(()));

    h.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[cfg_attr(
    miri,
    ignore = "requires Cranelift JIT/Wasmtime unsupported under Miri"
)]
async fn component_compile_link_and_entry_errors() {
    let h = Harness::boot();

    assert!(matches!(
        h.sandbox
            .compile_component(b"(component (core module $broken"),
        Err(WasmSandboxError::CompileFailed(_))
    ));
    // コアモジュールは Component としては受け付けない
    assert!(matches!(
        h.sandbox.compile_component(b"(module)"),
        Err(WasmSandboxError::CompileFailed(_))
    ));
    // AOT 事前コンパイル
    let aot = h
        .sandbox
        .precompile_component(GuestBuilder::new().build().as_bytes())
        .expect("precompile");
    assert_ne!(
        aot,
        Vec::<u8>::new(),
        "precompiled artifact must not be empty"
    );

    let config = || ComponentRunConfig {
        fuel_limit: 1_000_000,
        agent_id: "component-bot".to_string(),
        bound_token: h.token.clone(),
        initial_branch: None,
    };

    // `run` をエクスポートしない Component
    let no_entry = h
        .sandbox
        .compile_component(b"(component)")
        .expect("empty component");
    assert!(matches!(
        h.sandbox
            .run_component_guest(no_entry, config(), h.store.clone())
            .await,
        Err(WasmSandboxError::EntryNotFound(ref name)) if name == "run"
    ));

    // ホストが提供しないインターフェースをインポートする Component はリンクできない
    let unknown_import = h
        .sandbox
        .compile_component(
            br#"(component (import "evil:host/syscall" (instance (export "exec" (func)))))"#,
        )
        .expect("component with unknown import");
    assert!(matches!(
        h.sandbox
            .run_component_guest(unknown_import, config(), h.store.clone())
            .await,
        Err(WasmSandboxError::InstantiateFailed(_))
    ));

    h.shutdown().await;
}
