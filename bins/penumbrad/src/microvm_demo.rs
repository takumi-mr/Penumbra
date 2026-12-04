//! `--microvm-demo`：実 microVM の中のツールが VFS を編集し、人間が承認するまでの一連の流れ
//! （ADR-0098）。
//!
//! VM は封鎖を適用していないプロセスからしか起動できないため、`--no-lockdown` を明示した
//! ときだけ動く。イメージ置き場（`--vm-images`）は
//! `penumbra_vmm_firecracker` の `microvm_image` で作る。

use crate::{MicroVmSetup, build_sandbox_registry, store_config};
use penumbra_capability::{CapabilityAuthority, CapabilityManifest, SideEffectLevel};
use penumbra_hal::hypervisor::{HypervisorKind, HypervisorStatus};
use penumbra_sandbox::{
    EmulationPolicy, ImageFormat, SandboxImage, SandboxLimits, SandboxSpec, VfsHandle,
    WorkloadClass,
};
use penumbra_store::OsCoreStore;
use penumbra_vfs::{VfsAction, VfsDomain, VfsState};
use std::sync::Arc;

const APPROVER: &str = "human";
const AGENT: &str = "vm-agent";
/// ゲストの実時間の上限（ミリ秒、ADR-0067）。
const GUEST_BUDGET_MS: u64 = 60_000;

const SEED: [(&str, &str); 3] = [
    ("notes.txt", "hello from the host\nsecond line\n"),
    ("docs/readme.txt", "docs\n"),
    ("scratch.tmp", "temporary\n"),
];

/// 起動引数は VMM ごとに違う。`--` より後ろがゲストエージェントの引数（ADR-0068）。
/// vfkit（Hypervisor.framework）ではコンソールが `hvc0` で、VM を止めるには電源オフが要る
/// （ADR-0099）。
fn image_manifest(status: &HypervisorStatus) -> Vec<u8> {
    let manifest: &[u8] = if *status == HypervisorStatus::Available(HypervisorKind::Hvf) {
        br#"{"kernel":"vmlinux","initrd":"initrd.cpio","boot_args":"console=hvc0 panic=1 -- --poweroff uppercase"}"#
    } else {
        br#"{"kernel":"vmlinux","initrd":"initrd.cpio","boot_args":"console=ttyS0 reboot=k panic=1 pci=off -- uppercase"}"#
    };
    manifest.to_vec()
}

/// `base` から `draft` への変更を、`A`（追加）・`M`（変更）・`D`（削除）の行にする。
fn changes(base: &VfsState, draft: &VfsState) -> Vec<String> {
    let mut lines: Vec<String> = draft
        .files
        .iter()
        .filter_map(|(path, hash)| match base.files.get(path) {
            None => Some(format!("A {path}")),
            Some(old) if old != hash => Some(format!("M {path}")),
            Some(_) => None,
        })
        .collect();
    lines.extend(
        base.files
            .keys()
            .filter(|path| !draft.files.contains_key(*path))
            .map(|path| format!("D {path}")),
    );
    lines
}

/// 端末で承認を求める。`y` 以外（入力の終わりを含む）は承認しない。
async fn confirm() -> Result<bool, Box<dyn std::error::Error>> {
    println!("Commit this branch to Main? [y/N]");
    let line = tokio::task::spawn_blocking(|| {
        let mut line = String::new();
        std::io::stdin().read_line(&mut line).map(|_| line)
    })
    .await??;
    Ok(line.trim().eq_ignore_ascii_case("y"))
}

pub(crate) async fn run(
    hypervisor_status: HypervisorStatus,
    microvm_setup: Option<MicroVmSetup>,
    emulator_module: Option<Vec<u8>>,
) -> Result<(), Box<dyn std::error::Error>> {
    println!("=== Penumbra microVM demo ===");
    let authority = Arc::new(CapabilityAuthority::new_ephemeral(
        "penumbra-kernel",
        penumbra_hal::env::system(),
    ));
    let (store, loop_handle) = OsCoreStore::<VfsDomain>::spawn_with_config(
        authority.clone(),
        1,
        64,
        store_config(APPROVER, None),
    );
    for (path, content) in SEED {
        store
            .dispatch_human(
                APPROVER,
                VfsAction::WriteFile {
                    path: path.into(),
                    content: content.into(),
                    base_hash: None,
                },
            )
            .await?;
    }
    println!("[1] Main seeded with {} files", SEED.len());

    let registry = build_sandbox_registry(
        store.clone(),
        &hypervisor_status,
        microvm_setup,
        emulator_module,
    )?;
    // エミュレータへは切り替えない：実 VM がなければ失敗する
    let backend = registry
        .select(WorkloadClass::OsClass, EmulationPolicy::Refuse)
        .map_err(|e| format!("{e} (see the tier status above)"))?;

    let token = authority.approve_manifest(&CapabilityManifest {
        task_name: "Edit files in a microVM".to_string(),
        justification: "a tool in a microVM edits the VFS inside a ShadowBranch".to_string(),
        requested_subject: AGENT.to_string(),
        requested_actions: [
            "vfs.list_files",
            "vfs.read_file",
            "vfs.write_file",
            "vfs.write_binary_file",
            "vfs.delete_file",
        ]
        .into_iter()
        .map(String::from)
        .collect(),
        resource_prefix: "/vfs".to_string(),
        max_side_effect: SideEffectLevel::Reversible,
        ttl_ms: 300_000,
        max_effect_budget: 100,
    });
    let session = backend
        .start(SandboxSpec {
            image: SandboxImage {
                format: ImageFormat::DiskImage,
                bytes: image_manifest(&hypervisor_status),
            },
            agent_id: AGENT.to_string(),
            token,
            initial_branch: None,
            limits: SandboxLimits {
                cpu_budget: GUEST_BUDGET_MS,
            },
            entry: String::new(),
            vfs: Some(VfsHandle {
                mount_prefix: String::new(),
                read_only: false,
            }),
            network: None,
        })
        .await?;
    println!("[2] Booting the microVM (the capability token stays on the host)");
    let console = session.console();
    let report = session.run().await;
    let guest_output = console.map(|c| c.snapshot()).unwrap_or_default();
    let report = match report {
        Ok(report) if report.outcome.is_ok() => report,
        other => {
            eprintln!("--- guest console ---\n{guest_output}");
            let why = match other {
                Ok(report) => report.outcome.err().unwrap_or_default(),
                Err(e) => e.to_string(),
            };
            return Err(format!("the guest failed: {why}").into());
        }
    };
    for line in guest_output
        .lines()
        .filter(|l| l.starts_with("SYNC ") || l.starts_with("PUSH "))
    {
        println!("    guest: {line}");
    }
    let branch = report
        .active_branch
        .ok_or("the guest changed nothing, so there is no branch")?;
    println!(
        "[3] The guest finished (tier={}, {} calls, {} ms)",
        report.tier, report.dispatched_count, report.cpu_consumed
    );

    let snapshot = store.snapshot();
    let draft = snapshot
        .shadow_branches
        .get(&branch)
        .ok_or("the branch is gone")?
        .draft_state
        .clone();
    println!(
        "[4] Changes held in ShadowBranch {:?}, Main untouched:",
        branch.0
    );
    for line in changes(&snapshot.main_state, &draft) {
        println!("    {line}");
    }

    if confirm().await? {
        store.approve_branch(APPROVER, branch, None).await?;
        let left = changes(&store.snapshot().main_state, &draft);
        if !left.is_empty() {
            return Err(format!("Main differs from the approved branch: {left:?}").into());
        }
        println!("[5] Approved: committed to Main");
    } else {
        store.reject_branch(APPROVER, branch).await?;
        println!("[5] Not approved: the branch is discarded, Main is unchanged");
    }

    store.shutdown().await;
    let _ = loop_handle.await;
    println!("=== Penumbra microVM demo finished ===");
    Ok(())
}
