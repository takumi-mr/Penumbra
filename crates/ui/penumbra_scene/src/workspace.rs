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
//! - アプリの起動・終了・再起動のボタンもここでカーネルとして作る（ADR-0106）。ID は
//!   `kernel:` で始まるので、アプリは偽装できない。意味は [`shell_command`] で取り出す。
//! - 異常終了したアプリの画面は捨て、停止の表示と再起動のボタンに置き換える。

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
/// アプリが使えないノードの種類（カーネルの承認画面・ランチャー・停止表示用）。
const KERNEL_KINDS: [&str; 5] = [
    "SecureChromeApprovalGate",
    "KernelButton",
    "ShellButton",
    "CardCloseButton",
    "StoppedNotice",
];
/// 起動ボタンのノード ID の接頭辞。
const LAUNCH_PREFIX: &str = "kernel:launch/";
/// 終了ボタンのノード ID の接頭辞。
const CLOSE_PREFIX: &str = "kernel:close/";
/// 再起動ボタンのノード ID の接頭辞。
const RESTART_PREFIX: &str = "kernel:restart/";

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
    /// 異常終了したか。`true` なら `view` は描かず、承認枠の対象にもしない。
    pub stopped: bool,
}

/// ランチャーに並べる 1 つのアプリ。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LauncherEntry {
    /// アプリの ID（[`AppFrame::app_id`] と同じ規則）。
    pub app_id: String,
    /// ボタンに出す名前。アプリを登録する側が付ける。
    pub title: String,
    /// 起動中か。起動中のアプリのボタンは押せない（1 つの ID につき 1 つだけ動かす）。
    pub running: bool,
}

/// 画面全体の入力：並べるアプリと、ランチャーの内容。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct WorkspaceFrame {
    pub apps: Vec<AppFrame>,
    pub launcher: Vec<LauncherEntry>,
}

/// カーネルが作ったボタンが表す、アプリの管理操作。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShellCommand {
    Launch(String),
    Close(String),
    Restart(String),
}

/// ノード ID がカーネルの起動・終了・再起動ボタンなら、その操作を返す。
#[must_use]
pub fn shell_command(node_id: &str) -> Option<ShellCommand> {
    let parse = |prefix: &str| {
        node_id
            .strip_prefix(prefix)
            .filter(|app| valid_app_id(app))
            .map(str::to_string)
    };
    parse(LAUNCH_PREFIX)
        .map(ShellCommand::Launch)
        .or_else(|| parse(CLOSE_PREFIX).map(ShellCommand::Close))
        .or_else(|| parse(RESTART_PREFIX).map(ShellCommand::Restart))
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

/// 承認枠の対象：並び順で最初の承認待ちのアプリ。停止したアプリは承認できないので除く。
#[must_use]
pub fn approval_owner(apps: &[AppFrame]) -> Option<&AppFrame> {
    apps.iter().find(|a| a.awaiting_approval && !a.stopped)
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

fn node(
    id: String,
    kind: &str,
    label: &str,
    enabled: bool,
    layer_tag: u8,
    children: Vec<ViewNodeIr>,
) -> ViewNodeIr {
    ViewNodeIr {
        id,
        kind: kind.to_string(),
        label: label.to_string(),
        enabled,
        layer_tag,
        diff_badge: None,
        children,
    }
}

fn kernel_node(id: &str, kind: &str, label: &str, children: Vec<ViewNodeIr>) -> ViewNodeIr {
    node(id.to_string(), kind, label, true, 2, children)
}

/// 1 つのアプリのカード。中身の前に、カーネルの終了ボタンを置く。
fn app_card(app: &AppFrame) -> ViewNodeIr {
    let id = &app.app_id;
    let mut children = vec![node(
        format!("{CLOSE_PREFIX}{id}"),
        "CardCloseButton",
        "X",
        true,
        0,
        Vec::new(),
    )];
    if app.stopped {
        children.push(node(
            format!("kernel:stopped/{id}"),
            "StoppedNotice",
            "APP STOPPED",
            false,
            0,
            Vec::new(),
        ));
        children.push(node(
            format!("{RESTART_PREFIX}{id}"),
            "ShellButton",
            "Restart",
            true,
            0,
            Vec::new(),
        ));
    } else {
        children.extend(app.view.children.iter().filter_map(|c| sanitize(id, c)));
    }
    // カードの `enabled` は「入力の対象として選ばれている」を表す
    node(
        format!("{CARD_ID_PREFIX}{id}"),
        "AppCard",
        &app.title,
        app.focused,
        0,
        children,
    )
}

/// 複数のアプリの画面を、ランチャーと、アプリごとのカードを並べた 1 つの木にまとめる。
///
/// # Errors
/// アプリの ID が不正か重複している場合。
pub fn compose_workspace(frame: &WorkspaceFrame) -> Result<ViewNodeIr, WorkspaceError> {
    let check = |ids: &mut std::collections::BTreeSet<String>, id: &str| {
        if !valid_app_id(id) {
            return Err(WorkspaceError::InvalidAppId(id.to_string()));
        }
        if !ids.insert(id.to_string()) {
            return Err(WorkspaceError::DuplicateAppId(id.to_string()));
        }
        Ok(())
    };

    let mut listed = std::collections::BTreeSet::new();
    let mut buttons = Vec::with_capacity(frame.launcher.len());
    for entry in &frame.launcher {
        check(&mut listed, &entry.app_id)?;
        buttons.push(node(
            format!("{LAUNCH_PREFIX}{}", entry.app_id),
            "ShellButton",
            &entry.title,
            !entry.running,
            0,
            Vec::new(),
        ));
    }

    let mut seen = std::collections::BTreeSet::new();
    let mut cards = Vec::with_capacity(frame.apps.len());
    for app in &frame.apps {
        check(&mut seen, &app.app_id)?;
        cards.push(app_card(app));
    }

    let mut children = vec![
        node(
            "kernel:launcher".to_string(),
            "LauncherBar",
            "Apps",
            true,
            0,
            buttons,
        ),
        node("kernel:cards".to_string(), "CardRow", "", true, 0, cards),
    ];

    if approval_owner(&frame.apps).is_some() {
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

    Ok(node(
        "root:desktop".to_string(),
        "Desktop",
        "Penumbra",
        true,
        0,
        children,
    ))
}
