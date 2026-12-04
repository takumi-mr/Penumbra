//! 複数のアプリを 1 枚の画面にまとめる（GPU に依存しない純粋関数、ADR-0095）。
//!
//! 各アプリは自分の画面を `ViewNodeIr`（意味の木）として渡し、画素は描かない。ここで
//! それぞれをアプリのカード（`AppCard`）に入れ、ノードの ID をアプリごとの名前空間
//! （`app:<id>/...`）へ移してから 1 つの木にまとめる。
//!
//! - アプリが出した Layer 2・`kernel:` の ID・カーネル用の種類のノードは捨てる。アプリは
//!   `Secure Chrome` を名乗れない。
//! - 承認待ちのアプリがあれば、承認枠（Layer 2）はここで、カーネルとして 1 つだけ作る。
//!   対象は並び順で最初の承認待ちのアプリ（[`approval_owner`]）。

use penumbra_core::core_types::ViewNodeIr;
use thiserror::Error;

/// アプリのノード ID の名前空間の接頭辞。
pub const APP_ID_PREFIX: &str = "app:";
/// アプリのカードのノード ID の接頭辞。
pub const CARD_ID_PREFIX: &str = "card:";
/// AI のプレビュー（Layer 1）のノード ID の接頭辞。合成後も先頭に残す。
const SHADOW_PREFIX: &str = "shadow:";
/// カーネルが予約するノード ID の接頭辞（ADR-0019）。
const KERNEL_PREFIX: &str = "kernel:";
/// アプリが使えないノードの種類（カーネルの承認画面用）。
const KERNEL_KINDS: [&str; 2] = ["SecureChromeApprovalGate", "KernelButton"];

/// 画面にまとめる 1 つのアプリ。ドメインの型には依らない。
#[derive(Debug, Clone, PartialEq)]
pub struct AppFrame {
    /// アプリの ID（英小文字・数字・`-`、1〜32 文字）。
    pub app_id: String,
    /// カードの見出し。承認枠にも対象として出すので、アプリ自身ではなく、アプリを登録する側が付ける。
    pub title: String,
    /// アプリの画面（`StateDomain::project_view` の結果）。根の子がカードの中身になる。
    pub view: ViewNodeIr,
    /// 取り消せない操作が人間の承認待ちか。
    pub awaiting_approval: bool,
    /// AI のプレビューの差分の数。
    pub diff_count: usize,
    /// 入力の対象として選ばれているか（キー操作はこのアプリへ送る）。
    pub focused: bool,
}

/// [`compose_workspace`] が返すエラー。
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum WorkspaceError {
    #[error("invalid app id '{0}': use 1-32 lowercase letters, digits or '-'")]
    InvalidAppId(String),
    #[error("duplicate app id '{0}'")]
    DuplicateAppId(String),
}

fn valid_app_id(id: &str) -> bool {
    (1..=32).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// アプリのノード ID を名前空間へ移す。AI のプレビューの `shadow:` は先頭に残し、
/// `shadow:<x>` と `<x>` の対応（Layer 1 の差分の検出）を保つ。
#[must_use]
pub fn namespaced_id(app_id: &str, id: &str) -> String {
    match id.strip_prefix(SHADOW_PREFIX) {
        Some(rest) => format!("{SHADOW_PREFIX}{APP_ID_PREFIX}{app_id}/{rest}"),
        None => format!("{APP_ID_PREFIX}{app_id}/{id}"),
    }
}

/// 合成後のノード ID から、アプリの ID と元の ID を取り出す（[`namespaced_id`] の逆）。
/// カードの ID（`card:<id>`）は、元の ID を空文字列として返す。
#[must_use]
pub fn split_node_id(id: &str) -> Option<(String, String)> {
    if let Some(app) = id.strip_prefix(CARD_ID_PREFIX) {
        return valid_app_id(app).then(|| (app.to_string(), String::new()));
    }
    let (shadow, rest) = match id.strip_prefix(SHADOW_PREFIX) {
        Some(rest) => (SHADOW_PREFIX, rest),
        None => ("", id),
    };
    let (app, original) = rest.strip_prefix(APP_ID_PREFIX)?.split_once('/')?;
    valid_app_id(app).then(|| (app.to_string(), format!("{shadow}{original}")))
}

/// 承認枠の対象：並び順で最初の承認待ちのアプリ。
#[must_use]
pub fn approval_owner(apps: &[AppFrame]) -> Option<&AppFrame> {
    apps.iter().find(|a| a.awaiting_approval)
}

/// アプリのノードを名前空間へ移し、カーネル用のノードを部分木ごと捨てる。
fn sanitize(app_id: &str, node: &ViewNodeIr) -> Option<ViewNodeIr> {
    if node.layer_tag >= 2
        || node.id.starts_with(KERNEL_PREFIX)
        || KERNEL_KINDS.contains(&node.kind.as_str())
    {
        return None;
    }
    Some(ViewNodeIr {
        id: namespaced_id(app_id, &node.id),
        kind: node.kind.clone(),
        label: node.label.clone(),
        enabled: node.enabled,
        layer_tag: node.layer_tag,
        diff_badge: node.diff_badge.clone(),
        children: node
            .children
            .iter()
            .filter_map(|c| sanitize(app_id, c))
            .collect(),
    })
}

fn kernel_node(id: &str, kind: &str, label: &str, children: Vec<ViewNodeIr>) -> ViewNodeIr {
    ViewNodeIr {
        id: id.to_string(),
        kind: kind.to_string(),
        label: label.to_string(),
        enabled: true,
        layer_tag: 2,
        diff_badge: None,
        children,
    }
}

/// 複数のアプリの画面を、アプリごとのカードを並べた 1 つの木にまとめる。
///
/// # Errors
/// アプリの ID が不正か重複している場合。
pub fn compose_workspace(apps: &[AppFrame]) -> Result<ViewNodeIr, WorkspaceError> {
    let mut seen = std::collections::BTreeSet::new();
    let mut children = Vec::with_capacity(apps.len() + 1);
    for app in apps {
        if !valid_app_id(&app.app_id) {
            return Err(WorkspaceError::InvalidAppId(app.app_id.clone()));
        }
        if !seen.insert(app.app_id.as_str()) {
            return Err(WorkspaceError::DuplicateAppId(app.app_id.clone()));
        }
        children.push(ViewNodeIr {
            id: format!("{CARD_ID_PREFIX}{}", app.app_id),
            kind: "AppCard".to_string(),
            label: app.title.clone(),
            // カードの `enabled` は「入力の対象として選ばれている」を表す
            enabled: app.focused,
            layer_tag: 0,
            diff_badge: None,
            children: app
                .view
                .children
                .iter()
                .filter_map(|c| sanitize(&app.app_id, c))
                .collect(),
        });
    }

    if approval_owner(apps).is_some() {
        children.push(kernel_node(
            "kernel:secure_chrome",
            "SecureChromeApprovalGate",
            "Secure Chrome",
            vec![
                kernel_node("kernel:btn_approve", "KernelButton", "Approve", Vec::new()),
                kernel_node("kernel:btn_reject", "KernelButton", "Reject", Vec::new()),
            ],
        ));
    }

    Ok(ViewNodeIr {
        id: "root:desktop".to_string(),
        kind: "Desktop".to_string(),
        label: "Penumbra".to_string(),
        enabled: true,
        layer_tag: 0,
        diff_badge: None,
        children,
    })
}
