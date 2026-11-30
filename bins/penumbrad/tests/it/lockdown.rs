//! `penumbrad` バイナリのシステムコール封鎖（ADR-0040）。
//!
//! 封鎖はプロセス単位で取り消せないため、ビルド済みの `penumbrad` を子プロセスとして起動して検証する。

use std::io::Write;
use std::process::{Command, Output, Stdio};

fn penumbrad(args: &[&str], stdin: &str) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_penumbrad"))
        .args(args)
        .env("RUST_LOG", "penumbrad=info")
        .env("NO_COLOR", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn penumbrad");
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(stdin.as_bytes())
        .expect("write stdin");
    child.wait_with_output().expect("wait penumbrad")
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[test]
#[cfg_attr(miri, ignore = "spawns the penumbrad binary")]
fn boot_demo_runs_under_default_lockdown() {
    let out = penumbrad(&[], "");
    let stdout = text(&out.stdout);
    assert!(out.status.success(), "{stdout}\n{}", text(&out.stderr));
    assert!(
        stdout.contains("Penumbra Core Demo Finished Cleanly"),
        "{stdout}"
    );
    // ログは demo モードでは stdout へ出る
    assert!(stdout.contains("mode=best-effort"), "{stdout}");
    if cfg!(target_os = "linux") {
        assert!(stdout.contains("seccomp=Enforced"), "{stdout}");
        assert!(stdout.contains("landlock="), "{stdout}");
        assert!(!stdout.contains("landlock=NotEnforced"), "{stdout}");
    } else {
        assert!(stdout.contains("landlock=Unsupported"), "{stdout}");
    }
}

#[test]
#[cfg_attr(miri, ignore = "spawns the penumbrad binary")]
fn no_lockdown_flag_disables_lockdown() {
    let out = penumbrad(&["--no-lockdown"], "");
    let stdout = text(&out.stdout);
    assert!(out.status.success(), "{stdout}\n{}", text(&out.stderr));
    assert!(stdout.contains("syscall lockdown disabled"), "{stdout}");
    assert!(
        stdout.contains("Penumbra Core Demo Finished Cleanly"),
        "{stdout}"
    );
}

#[test]
#[cfg_attr(miri, ignore = "spawns the penumbrad binary")]
fn unknown_lockdown_mode_is_rejected_before_startup() {
    let out = penumbrad(&["--lockdown=permissive"], "");
    let stderr = text(&out.stderr);
    assert!(!out.status.success());
    assert!(
        stderr.contains("unknown lockdown mode 'permissive'"),
        "{stderr}"
    );
    assert!(!text(&out.stdout).contains("Boot Sequence"));
}

/// MCP stdio サーバー（ループバック TCP の承認コンソールを含む）が strict 封鎖下で応答する。
#[cfg(target_os = "linux")]
#[test]
#[cfg_attr(miri, ignore = "spawns the penumbrad binary")]
fn mcp_stdio_serves_requests_under_strict_lockdown() {
    let requests = concat!(
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#,
        "\n",
    );
    let out = penumbrad(&["--mcp-stdio", "--lockdown=strict"], requests);
    let stdout = text(&out.stdout);
    let stderr = text(&out.stderr);
    assert!(out.status.success(), "{stdout}\n{stderr}");
    assert!(stderr.contains("mode=strict"), "{stderr}");
    assert!(stderr.contains("seccomp=Enforced"), "{stderr}");
    assert!(
        stderr.contains("Approval Console listening on 127.0.0.1:"),
        "{stderr}"
    );

    let responses: Vec<serde_json::Value> = stdout
        .lines()
        .map(|l| serde_json::from_str(l).expect("JSON-RPC response"))
        .collect();
    assert_eq!(responses.len(), 2, "{stdout}");
    assert!(responses[0]["result"].is_object(), "{stdout}");
    assert!(
        responses[1]["result"]["tools"]
            .as_array()
            .is_some_and(|tools| !tools.is_empty()),
        "{stdout}"
    );
}
