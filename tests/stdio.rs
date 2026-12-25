//! Exercise the installed CLI boundary without a model, credentials or a Codex installation.
#![cfg(unix)]

use std::{
    fs,
    io::Write,
    os::unix::fs::PermissionsExt,
    process::{Command, Output, Stdio},
};

use serde_json::{Value, json};

// Replay server messages and record the client's JSON independently of field order.
fn run(server: &str, key: Option<&str>) -> (Output, Vec<Value>) {
    run_with_args(server, key, &["-m", "demo"])
}

fn run_with_args(server: &str, key: Option<&str>, args: &[&str]) -> (Output, Vec<Value>) {
    run_with_keys(server, key, None, args)
}

fn run_with_keys(
    server: &str,
    key: Option<&str>,
    deepseek_key: Option<&str>,
    args: &[&str],
) -> (Output, Vec<Value>) {
    let dir = tempfile::tempdir().unwrap();
    let codex = dir.path().join("desktop-codex");
    fs::write(
        &codex,
        format!(
            r#"#!/bin/sh
set -eu
[ "$1" = app-server ] && [ "$2" = --listen ] && [ "$3" = stdio:// ] || exit 1
receive() {{
    IFS= read -r line || return 1
    printf '%s\n' "$line" >> messages
}}
receive
echo '{{"id":1,"result":{{}}}}'
receive
receive
{server}
"#
        ),
    )
    .unwrap();
    fs::set_permissions(&codex, fs::Permissions::from_mode(0o755)).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_tsh"));
    command
        .current_dir(dir.path())
        .env("PATH", dir.path())
        .env("DSH_HOME", dir.path().join("isolated-dsh"))
        .env_remove("TSH_CODEX")
        .env("CODEX_APP_RUNTIME_CLI_PATH", &codex)
        .env_remove("CODEX_API_KEY")
        .env_remove("DEEPSEEK_API_KEY");
    if let Some(key) = deepseek_key {
        command.env("DEEPSEEK_API_KEY", key);
    }
    if let Some(key) = key {
        command.env("CODEX_API_KEY", key);
    }
    let mut child = command
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"hello\nworld\n")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    let messages = fs::read_to_string(dir.path().join("messages"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    (output, messages)
}

#[test]
fn checks_effort_against_the_providers_paginated_catalog_before_sending_input() {
    let server = r#"
echo '{"id":2,"result":{"thread":{"id":"t"},"model":"demo","modelProvider":"custom"}}'
receive
echo '{"id":3,"result":{"data":[{"model":"other"}],"nextCursor":"next"}}'
receive
echo '{"id":4,"result":{"data":[{"model":"demo","supportedReasoningEfforts":[{"reasoningEffort":"high"}]}]}}'
if receive; then
    echo '{"id":5,"result":{"turn":{"id":"a"}}}'
    echo '{"method":"item/completed","params":{"threadId":"t","turnId":"a","item":{"type":"agentMessage","text":"done"}}}'
    echo '{"method":"turn/completed","params":{"threadId":"t","turn":{"id":"a","status":"completed"}}}'
fi
"#;
    let (output, messages) = run_with_args(server, None, &["-m", "demo", "-e", "high"]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b"done\n");
    assert_eq!(
        messages[2]["params"],
        json!({"ephemeral":true,"model":"demo","config":{"model_reasoning_effort":"high"}})
    );
    assert_eq!(messages[3]["method"], "model/list");
    assert_eq!(messages[3]["params"], json!({"modelProvider":"custom"}));
    assert_eq!(
        messages[4]["params"],
        json!({"modelProvider":"custom","cursor":"next"})
    );
    assert_eq!(messages[5]["method"], "turn/start");

    let (output, messages) = run_with_args(server, None, &["--effort", "unknown"]);
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("Unsupported reasoning effort"));
    assert!(messages.iter().all(|m| m["method"] != "turn/start"));
}

#[test]
fn handles_interleaved_requests_and_only_prints_the_final_answer() {
    let (output, messages) = run(
        r#"
echo 'server diagnostics' >&2
echo '{"id":2,"result":{"thread":{"id":"t"},"model":"demo"}}'
receive
# The server can reuse a pending client ID for its own request.
echo '{"id":3,"method":"item/commandExecution/requestApproval","params":{"command":"ls"}}'
echo '{"method":"item/agentMessage/delta","params":{"threadId":"t","turnId":"a","itemId":"i","delta":"partial"}}'
echo '{"id":3,"result":{"turn":{"id":"a"}}}'
receive
echo '{"method":"item/fileChange/patchUpdated","params":{"threadId":"child","itemId":"i","changes":[{"path":"demo","kind":{"type":"add"},"diff":"hello"}]}}'
echo '{"id":"patch","method":"item/fileChange/requestApproval","params":{"threadId":"child","itemId":"i"}}'
receive
echo '{"id":"other","method":"future/request","params":{}}'
receive
echo '{"method":"error","params":{"threadId":"t","turnId":"a","error":{"message":"retry"},"willRetry":true}}'
echo '{"method":"item/completed","params":{"threadId":"t","turnId":"a","item":{"type":"agentMessage","text":"final"}}}'
echo '{"method":"item/completed","params":{"threadId":"child","turnId":"a","item":{"type":"agentMessage","text":"ignore"}}}'
echo '{"method":"turn/completed","params":{"threadId":"t","turn":{"id":"a","status":"completed"}}}'
# Closing stdin must let the server finish cleanly.
if receive; then exit 2; fi
"#,
        None,
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, b"final\n");
    assert_eq!(messages[0]["method"], "initialize");
    assert_eq!(
        messages[0]["params"]["capabilities"]["requiredHumanApproval"],
        false
    );
    assert_eq!(messages[1], json!({"method":"initialized"}));
    assert_eq!(messages[2]["method"], "thread/start");
    assert_eq!(
        messages[2]["params"],
        json!({"ephemeral":true,"model":"demo"})
    );
    assert_eq!(messages[3]["method"], "turn/start");
    assert_eq!(messages[3]["params"]["threadId"], "t");
    assert_eq!(messages[3]["params"]["input"][0]["text"], "hello\nworld\n");
    assert_eq!(messages[4], json!({"id":3,"result":{"decision":"decline"}}));
    assert_eq!(
        messages[5],
        json!({"id":"patch","result":{"decision":"decline"}})
    );
    assert_eq!(messages[6]["error"]["code"], -32601);
}

#[test]
fn refuses_to_send_an_environment_key_to_persistent_storage() {
    let (output, messages) = run(
        r#"
echo '{"id":2,"result":{"config":{"cli_auth_credentials_store":"file"}}}'
if receive; then exit 2; fi
"#,
        Some("fake-key"),
    );
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("Refusing to persist"));
    assert_eq!(messages.last().unwrap()["method"], "config/read");
    assert!(!format!("{messages:?}").contains("fake-key"));
}

#[test]
fn reports_server_errors_without_writing_to_stdout() {
    let (output, _) = run(
        r#"
echo '{"id":2,"error":{"code":-32602,"message":"unknown model"}}'
"#,
        None,
    );
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("unknown model"));
}

#[test]
fn explicit_path_override_reports_a_missing_local_cli() {
    let empty = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_tsh"))
        .arg("hello")
        .env("PATH", empty.path())
        .env("CODEX_APP_RUNTIME_CLI_PATH", "/bin/sh")
        .env("TSH_CODEX", "codex")
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("Install the Codex CLI"));
}

#[test]
fn default_deepseek_model_checks_credentials_before_the_first_prompt() {
    let server = r#"
echo '{"id":2,"result":{"thread":{"id":"implicit"},"model":"deepseek-flash","modelProvider":"deepseek","reasoningEffort":"high"}}'
receive
echo '{"id":3,"result":{"defaultProviderId":"deepseek","data":[{"id":"deepseek","baseUrl":"https://api.deepseek.com","settings":{"auth":{"mode":"env","envKey":"DEEPSEEK_API_KEY"}}}]}}'
if receive; then
    echo '{"id":4,"result":{"thread":{"id":"configured"},"model":"deepseek-flash","modelProvider":"deepseek"}}'
    receive
    echo '{"id":5,"result":{}}'
    receive
    echo '{"id":6,"result":{"turn":{"id":"first"}}}'
    echo '{"method":"item/completed","params":{"threadId":"configured","turnId":"first","item":{"type":"agentMessage","text":"done"}}}'
    echo '{"method":"turn/completed","params":{"threadId":"configured","turn":{"id":"first","status":"completed"}}}'
fi
"#;
    let (output, requests) = run_with_args(server, None, &[]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("DEEPSEEK_API_KEY"));
    assert_eq!(requests[3]["method"], "modelProvider/list");
    assert!(requests.iter().all(|req| req["method"] != "turn/start"));

    let (output, requests) = run_with_keys(server, None, Some("dummy-secret"), &[]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b"done\n");
    assert_eq!(requests[4]["params"]["modelProvider"], "deepseek");
    assert_eq!(requests[5]["method"], "thread/unsubscribe");
    assert_eq!(requests[6]["params"]["threadId"], "configured");
    assert!(!format!("{requests:?}").contains("dummy-secret"));
}

#[test]
fn deepseek_uses_a_thread_local_catalog_and_never_serializes_the_key() {
    let server = r#"
echo '{"id":2,"result":{"defaultProviderId":"openai","data":[{"id":"openai"}]}}'
if receive; then
    echo '{"id":3,"result":{"thread":{"id":"t"},"model":"deepseek-flash","modelProvider":"deepseek"}}'
    if receive; then
        echo '{"id":4,"result":{"turn":{"id":"a"}}}'
        echo '{"method":"item/completed","params":{"threadId":"t","turnId":"a","item":{"type":"agentMessage","text":"done"}}}'
        echo '{"method":"turn/completed","params":{"threadId":"t","turn":{"id":"a","status":"completed"}}}'
    fi
fi
"#;
    let args = ["-m", "deepseek-flash", "-e", "max"];
    let (output, requests) = run_with_keys(server, None, Some("dummy-secret"), &args);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b"done\n");
    assert!(!format!("{requests:?}").contains("dummy-secret"));
    assert_eq!(requests[2]["method"], "modelProvider/list");
    let params = &requests[3]["params"];
    assert_eq!(params["modelProvider"], "deepseek");
    assert_eq!(params["ephemeral"], true);
    let config = &params["config"];
    assert_eq!(config["model_reasoning_effort"], "max");
    let provider = &config["model_providers"]["deepseek"];
    assert_eq!(provider["env_key"], "DEEPSEEK_API_KEY");
    assert_eq!(provider["base_url"], "https://api.deepseek.com");
    assert_eq!(provider["wire_api"], "responses");
    assert!(!std::path::Path::new(config["model_catalog_json"].as_str().unwrap()).exists());

    let (output, requests) = run_with_args(server, None, &args);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("DEEPSEEK_API_KEY"));
    assert_eq!(requests.len(), 3);

    let (output, requests) = run_with_keys(
        server,
        None,
        Some("fake"),
        &["-m", "deepseek-flash", "-e", "medium"],
    );
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("Unsupported reasoning effort"));
    assert!(requests.iter().all(|r| r["method"] != "turn/start"));
}

#[test]
fn permission_flags_apply_before_the_first_prompt() {
    let server = r#"
echo '{"id":2,"result":{"thread":{"id":"t"},"model":"demo"}}'
receive
echo '{"id":3,"result":{}}'
receive
echo '{"id":4,"result":{"turn":{"id":"a"}}}'
echo '{"method":"item/completed","params":{"threadId":"t","turnId":"a","item":{"type":"agentMessage","text":"done"}}}'
echo '{"method":"turn/completed","params":{"threadId":"t","turn":{"id":"a","status":"completed"}}}'
"#;
    for (args, sandbox, approval) in [
        (&["--allow-all"][..], "dangerFullAccess", "never"),
        (&["--permissions", "allow-all"], "dangerFullAccess", "never"),
        (&["--permissions", "read-only"], "readOnly", "never"),
        (
            &["--permissions", "workspace"],
            "workspaceWrite",
            "on-request",
        ),
    ] {
        let (output, messages) = run_with_args(server, None, args);
        assert!(output.status.success(), "{output:?}");
        assert_eq!(output.stdout, b"done\n");
        assert_eq!(messages[3]["method"], "thread/settings/update");
        assert_eq!(
            messages[3]["params"],
            json!({
                "threadId":"t", "sandboxPolicy":{"type":sandbox}, "approvalPolicy":approval
            })
        );
        assert_eq!(messages[4]["method"], "turn/start");
    }
}

#[test]
fn rejected_permissions_stop_the_prompt() {
    let (output, messages) = run_with_args(
        r#"
echo '{"id":2,"result":{"thread":{"id":"t"},"model":"demo"}}'
receive
echo '{"id":3,"error":{"code":-32600,"message":"disallowed by policy"}}'
if receive; then exit 2; fi
"#,
        None,
        &["--allow-all"],
    );
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("disallowed by policy"));
    assert!(messages.iter().all(|m| m["method"] != "turn/start"));
}
