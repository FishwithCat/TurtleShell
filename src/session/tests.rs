//! Drive the real stdio client against scripted responses, without credentials.
use super::*;
use std::{fs, os::unix::fs::PermissionsExt};

pub(super) async fn client(dir: &tempfile::TempDir, script: &str) -> Client {
    let exe = dir.path().join("codex");
    fs::write(
        &exe,
        format!(
            r#"#!/bin/sh
set -eu
receive() {{
    IFS= read -r line
    printf '%s\n' "$line" >> requests
}}
receive
echo '{{"id":1,"result":{{}}}}'
receive
{script}
"#
        ),
    )
    .unwrap();
    fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
    Client::launch(exe, dir.path(), true, None, None)
        .await
        .unwrap()
}

pub(crate) async fn connect(dir: &tempfile::TempDir, script: &str) -> Session {
    let client = client(
        dir,
        &format!(
            r#"
receive
echo '{{"id":2,"result":{{"thread":{{"id":"a"}},"modelProvider":"openai","model":"gpt"}}}}'
{script}
"#
        ),
    )
    .await;
    let info = SessionInfo::initial(dir.path().into(), None, None, None);
    Session::connect(client, &info, Open::Chat, None)
        .await
        .unwrap()
        .0
}

pub(crate) fn requests(dir: &tempfile::TempDir) -> Vec<Value> {
    fs::read_to_string(dir.path().join("requests"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn choose(provider: &str, model: &str) -> Selection {
    Selection {
        provider: Some(provider.into()),
        model: model.into(),
        effort: Some("high".into()),
    }
}

async fn turn(session: &mut Session, prompt: &str) -> Result<String> {
    let id = session.start_turn(prompt.into()).await?;
    loop {
        let event = session.next_event().await?;
        if let Some(Update::Finished(result)) = session.handle_event(event, Some(&id)).await? {
            return result;
        }
    }
}

#[tokio::test]
async fn sends_ordered_image_inputs_but_replays_only_labels() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = connect(
        &dir,
        r#"
receive
echo '{"id":3,"result":{"turn":{"id":"1"}}}'
receive
echo '{"id":4,"result":{"turn":{"id":"2"}}}'
"#,
    )
    .await;
    session
        .start_turn_with_inputs(vec![
            Input::Image(b"first"),
            Input::Text(" vs ".into()),
            Input::Image(b"second"),
        ])
        .await
        .unwrap();
    session.history.finish("answer");
    assert_eq!(
        session.history.items()[0]["content"],
        json!([
            {"type":"input_text","text":"[Image] vs [Image]"}
        ])
    );
    session
        .start_turn_with_inputs(vec![Input::Image(b"first")])
        .await
        .unwrap();
    session.shutdown().await.unwrap();

    let sent = requests(&dir);
    let first = json!({"type":"image","url":"data:image/png;base64,Zmlyc3Q="});
    assert_eq!(sent[3]["method"], "turn/start");
    assert_eq!(
        sent[3]["params"]["input"],
        json!([
            first,
            {"type":"text","text":" vs ","text_elements":[]},
            {"type":"image","url":"data:image/png;base64,c2Vjb25k"}
        ])
    );
    assert_eq!(sent[4]["params"]["input"], json!([first]));
}

#[tokio::test]
async fn steering_keeps_accepted_inputs_and_tool_results_in_one_exchange() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = connect(&dir, r#"
receive
echo '{"id":3,"result":{"turn":{"id":"t"}}}'
echo '{"method":"item/completed","params":{"threadId":"a","turnId":"t","item":{"type":"commandExecution","id":"cmd","status":"completed","exitCode":0}}}'
receive
echo '{"method":"item/agentMessage/delta","params":{"threadId":"a","turnId":"t","itemId":"msg","delta":"ok"}}'
echo '{"id":4,"result":{"turnId":"t"}}'
receive
echo '{"id":5,"result":{"turnId":"t"}}'
receive
echo '{"id":6,"result":{"turnId":"other"}}'
receive
echo '{"method":"item/completed","params":{"threadId":"a","turnId":"t","item":{"type":"agentMessage","id":"msg","text":"ok"}}}'
echo '{"method":"turn/completed","params":{"threadId":"a","turn":{"id":"t","status":"completed"}}}'
echo '{"id":7,"error":{"code":-32600,"message":"no active turn"}}'
"#).await;
    let id = session.start_turn("first".into()).await.unwrap();
    let event = session.next_event().await.unwrap();
    assert!(matches!(
        session.handle_event(event, Some(&id)).await.unwrap(),
        Some(Update::Activity { .. })
    ));
    session
        .steer(&id, vec![Input::Text("看图".into()), Input::Image(b"png")])
        .await
        .unwrap();
    let event = session.next_event().await.unwrap();
    assert!(matches!(
        session.handle_event(event, Some(&id)).await.unwrap(),
        Some(Update::Delta { text, .. }) if text == "ok"
    ));
    session
        .steer(&id, vec![Input::Text("again".into())])
        .await
        .unwrap();
    assert!(
        session
            .steer(&id, vec![Input::Text("wrong".into())])
            .await
            .is_err()
    );
    let error = session
        .steer(&id, vec![Input::Text("late".into())])
        .await
        .unwrap_err();
    assert!(error.to_string().contains("no active turn"));
    assert!(session.history.is_empty());
    let event = session.next_event().await.unwrap();
    assert!(matches!(
        session.handle_event(event, Some(&id)).await.unwrap(),
        Some(Update::AgentMessage { .. })
    ));
    let event = session.next_event().await.unwrap();
    assert!(matches!(
        session.handle_event(event, Some(&id)).await.unwrap(),
        Some(Update::Finished(Ok(answer))) if answer == "ok"
    ));
    let replay = session.history.items();
    assert_eq!(replay.len(), 4);
    for (item, text) in replay.iter().zip(["first", "看图[Image]", "again"]) {
        assert_eq!(item["role"], "user");
        assert_eq!(item["content"][0]["text"], text);
    }
    assert_eq!(
        replay[3]["content"][0]["text"],
        "[Prior tool results]\nCommand completed (exit 0)\n\nok"
    );
    session.shutdown().await.unwrap();

    let sent = requests(&dir);
    assert_eq!(sent.len(), 8);
    for request in &sent[4..] {
        assert_eq!(request["method"], "turn/steer");
        assert_eq!(request["params"]["threadId"], "a");
        assert_eq!(request["params"]["expectedTurnId"], "t");
    }
    assert_eq!(
        sent[4]["params"]["input"],
        json!([
            {"type":"text","text":"看图","text_elements":[]},
            {"type":"image","url":"data:image/png;base64,cG5n"}
        ])
    );
}

#[tokio::test]
async fn deepseek_accepts_images_after_switching_from_pro_to_flash() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = connect(
        &dir,
        r#"
receive
echo '{"id":3,"result":{"defaultProviderId":"openai","data":[{"id":"deepseek"}]}}'
receive
echo '{"id":4,"result":{"thread":{"id":"b"},"modelProvider":"deepseek","model":"deepseek-v4-pro"}}'
receive
echo '{"id":5,"result":{}}'
receive
echo '{"id":6,"result":{}}'
receive
echo '{"id":7,"result":{"turn":{"id":"1"}}}'
"#,
    )
    .await;
    session
        .set_model(choose("deepseek", "deepseek-v4-pro"), None)
        .await
        .unwrap();
    let sent = requests(&dir);
    let path = sent[4]["params"]["config"]["model_catalog_json"]
        .as_str()
        .unwrap();
    let catalog: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    let modalities = |slug: &str| {
        &catalog["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["slug"] == slug)
            .unwrap()["input_modalities"]
    };
    assert_eq!(modalities("deepseek-flash"), &json!(["text", "image"]));
    assert_eq!(modalities("deepseek-v4-pro"), &json!(["text"]));

    let error = session
        .start_turn_with_inputs(vec![Input::Image(b"private")])
        .await
        .unwrap_err();
    assert!(error.to_string().contains("deepseek-flash"));
    assert!(session.history.is_empty());
    session
        .set_model(choose("deepseek", "deepseek-flash"), None)
        .await
        .unwrap();
    session
        .start_turn_with_inputs(vec![Input::Image(b"first")])
        .await
        .unwrap();
    session.shutdown().await.unwrap();

    let sent = requests(&dir);
    assert_eq!(sent[6]["method"], "thread/settings/update");
    assert_eq!(sent[7]["method"], "turn/start");
    assert_eq!(
        sent[7]["params"]["input"],
        json!([{"type":"image","url":"data:image/png;base64,Zmlyc3Q="}])
    );
}

#[tokio::test]
async fn chat_receives_each_message_and_call_but_replay_keeps_the_final_answer() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = connect(&dir, "").await;
    session.history.begin("ask".into());
    let item = |item: Value| json!({"threadId":"a","turnId":"1","item":item});
    let mut event =
        |method, params: Value| session.notification(method, &params, Some("1")).unwrap();
    let tool = item(
        json!({"type":"mcpToolCall","id":"tool","server":"files","tool":"read","arguments":{"key":"secret"}}),
    );
    assert!(matches!(
        event("item/completed", item(json!({"type":"agentMessage","id":"p","text":"progress"}))),
        Some(Update::AgentMessage { item_id: Some(id), text }) if id == "p" && text == "progress"
    ));
    let mut other = tool.clone();
    other["threadId"] = json!("child");
    assert!(event("item/started", other).is_none());
    assert!(matches!(
        event("item/started", tool.clone()),
        Some(Update::Activity { item_id, activity: Activity::Tool(name), state: ActivityState::Running }) if item_id == "tool" && name == "files.read"
    ));
    let mut failed = tool;
    failed["item"]["status"] = json!("failed");
    assert!(matches!(
        event("item/completed", failed),
        Some(Update::Activity { item_id, state: ActivityState::Failed, .. }) if item_id == "tool"
    ));
    assert!(matches!(
        event("item/completed", item(json!({"type":"commandExecution","id":"cmd","command":"pwd","exitCode":2,"status":"failed"}))),
        Some(Update::Activity { item_id, activity: Activity::Command(command), state: ActivityState::Exit(2) }) if item_id == "cmd" && command == "pwd"
    ));
    assert!(matches!(
        event("item/completed", item(json!({"type":"agentMessage","id":"answer","text":"final"}))),
        Some(Update::AgentMessage { item_id: Some(id), text }) if id == "answer" && text == "final"
    ));
    assert!(matches!(
        event("turn/completed", json!({"threadId":"a","turn":{"id":"1","status":"completed"}})),
        Some(Update::Finished(Ok(answer))) if answer == "final"
    ));
    let items = session.history.items();
    let replay = items[1]["content"][0]["text"].as_str().unwrap();
    assert!(replay.ends_with("final"));
    assert!(!replay.contains("progress") && !replay.contains("secret"));
    session.shutdown().await.unwrap();
}

#[tokio::test]
async fn returns_to_the_original_provider_with_each_exchange_once() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = connect(&dir, r#"
receive
echo '{"id":3,"result":{"turn":{"id":"1"}}}'
echo '{"method":"item/completed","params":{"threadId":"a","turnId":"1","item":{"type":"agentMessage","text":"first answer"}}}'
echo '{"method":"turn/completed","params":{"threadId":"a","turn":{"id":"1","status":"completed"}}}'
receive
echo '{"id":4,"result":{"defaultProviderId":"openai","data":[{"id":"deepseek"}]}}'
receive
echo '{"id":5,"result":{"thread":{"id":"b","modelProvider":"deepseek"},"model":"deepseek-flash"}}'
receive
echo '{"id":6,"result":{}}'
receive
echo '{"id":7,"result":{}}'
receive
echo '{"id":8,"result":{"data":[{"model":"gpt"},{"model":"hidden","hidden":true}]}}'
receive
echo '{"id":9,"result":{}}'
receive
echo '{"id":10,"result":{"turn":{"id":"2"}}}'
echo '{"method":"item/completed","params":{"threadId":"a","turnId":"2","item":{"type":"agentMessage","text":"stale"}}}'
echo '{"method":"item/completed","params":{"threadId":"b","turnId":"2","item":{"type":"agentMessage","text":"second answer"}}}'
echo '{"method":"turn/completed","params":{"threadId":"b","turn":{"id":"2","status":"completed"}}}'
receive
echo '{"id":11,"result":{"thread":{"id":"c"},"modelProvider":"openai","model":"gpt"}}'
receive
echo '{"id":12,"result":{}}'
receive
echo '{"id":13,"result":{}}'
receive
echo '{"id":14,"result":{"turn":{"id":"3"}}}'
"#).await;
    assert!(session.history.is_empty());
    assert_eq!(turn(&mut session, "one").await.unwrap(), "first answer");
    session
        .set_model(choose("deepseek", "deepseek-flash"), None)
        .await
        .unwrap();
    assert_eq!(session.info().provider.as_deref(), Some("deepseek"));
    let models = Session::default_models(&mut session.client, session.default_provider.as_deref())
        .await
        .unwrap();
    let models = Model::picker_models(models, session.default_provider());
    assert_eq!(
        models.iter().map(|m| m.name.as_str()).collect::<Vec<_>>(),
        ["gpt", "deepseek-flash", "deepseek-v4-pro"]
    );
    assert_eq!(models[0].provider.as_deref(), Some("openai"));
    assert_eq!(models[1].provider.as_deref(), Some("deepseek"));
    session
        .set_model(choose("deepseek", "deepseek-v4-pro"), None)
        .await
        .unwrap();
    assert_eq!(turn(&mut session, "two").await.unwrap(), "second answer");
    session
        .set_model(choose("openai", "gpt"), None)
        .await
        .unwrap();
    session.start_turn("three".into()).await.unwrap();
    session.shutdown().await.unwrap();

    let r = requests(&dir);
    assert_eq!(r[5]["params"]["modelProvider"], "deepseek");
    assert_eq!(r[5]["params"]["ephemeral"], false);
    assert!(r[5]["params"]["config"].get("model_providers").is_none());
    assert_eq!(r[6]["method"], "thread/inject_items");
    assert_eq!(r[6]["params"]["threadId"], "b");
    assert_eq!(r[7]["params"]["threadId"], "a");
    assert_eq!(r[8]["params"]["modelProvider"], "openai");
    assert_eq!(r[9]["method"], "thread/settings/update");
    assert_eq!(r[10]["params"]["threadId"], "b");
    assert_eq!(r[11]["params"]["modelProvider"], "openai");
    assert_eq!(r[12]["params"]["threadId"], "c");
    let items = r[12]["params"]["items"].as_array().unwrap();
    assert_eq!(items.len(), 4);
    assert_eq!(r[6]["params"]["items"], json!(&items[..2]));
    for (item, (role, kind, text)) in items.iter().zip([
        ("user", "input_text", "one"),
        ("assistant", "output_text", "first answer"),
        ("user", "input_text", "two"),
        ("assistant", "output_text", "second answer"),
    ]) {
        assert_eq!(
            *item,
            json!({"type":"message","role":role,"content":[{"type":kind,"text":text}]})
        );
    }
    assert_eq!(r[14]["params"]["threadId"], "c");
}

#[tokio::test]
async fn rejected_history_and_wrong_provider_keep_the_original_thread() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = connect(
        &dir,
        r#"
receive
echo '{"id":3,"result":{"defaultProviderId":"openai","data":[{"id":"deepseek"}]}}'
receive
echo '{"id":4,"result":{"thread":{"id":"b"},"modelProvider":"deepseek","model":"deepseek-flash"}}'
receive
echo '{"id":5,"error":{"code":-32600,"message":"replay rejected"}}'
receive
echo '{"id":6,"result":{}}'
receive
echo '{"id":7,"result":{"defaultProviderId":"openai","data":[{"id":"deepseek"}]}}'
receive
echo '{"id":8,"result":{"thread":{"id":"c"},"modelProvider":"wrong","model":"deepseek-flash"}}'
receive
echo '{"id":9,"result":{}}'
receive
echo '{"id":10,"result":{"turn":{"id":"1"}}}'
"#,
    )
    .await;
    session.history.begin("one".into());
    session.history.finish("answer");
    for reason in ["replay rejected", "did not select"] {
        let err = session
            .set_model(choose("deepseek", "deepseek-flash"), None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains(reason));
        assert_eq!(session.info().model, "gpt");
        assert_eq!(session.history.items().len(), 2);
    }
    session.start_turn("still here".into()).await.unwrap();
    session.shutdown().await.unwrap();
    let r = requests(&dir);
    for (i, thread) in [(6, "b"), (9, "c")] {
        assert_eq!(r[i]["method"], "thread/unsubscribe");
        assert_eq!(r[i]["params"]["threadId"], thread);
    }
    assert_eq!(r[10]["params"]["threadId"], "a");
}

#[tokio::test]
async fn new_chat_resets_history_only_after_a_successful_start() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = connect(
        &dir,
        r#"
receive
echo '{"id":3,"error":{"code":-32600,"message":"refused"}}'
receive
echo '{"id":4,"result":{"thread":{"id":"fresh"},"modelProvider":"openai","model":"gpt"}}'
receive
echo '{"id":5,"result":{}}'
receive
echo '{"id":6,"result":{"turn":{"id":"t"}}}'
"#,
    )
    .await;
    session.thread.info.effort = Some("high".into());
    session.history.begin("private".into());
    session.history.finish("old answer");
    session.history.save_summary(Some("old summary".into()));
    assert!(
        session
            .new_chat(session.info().selection(), None)
            .await
            .is_err()
    );
    assert_eq!(session.thread.id, "a");
    assert_eq!(session.history.items().len(), 3);
    session
        .new_chat(session.info().selection(), None)
        .await
        .unwrap();
    assert!(session.history.items().is_empty());
    session.start_turn("fresh question".into()).await.unwrap();
    session.shutdown().await.unwrap();
    let r = requests(&dir);
    assert_eq!(r[2]["params"]["ephemeral"], false);
    assert_eq!(r[4]["method"], "thread/start");
    assert_eq!(r[4]["params"]["ephemeral"], false);
    assert_eq!(r[4]["params"]["model"], "gpt");
    assert_eq!(r[4]["params"]["modelProvider"], "openai");
    assert_eq!(r[4]["params"]["config"]["model_reasoning_effort"], "high");
    assert_eq!(r[5]["params"]["threadId"], "a");
    assert_eq!(r[6]["params"]["threadId"], "fresh");
    assert!(!format!("{r:?}").contains("old summary"));
    assert!(r.iter().all(|req| req["method"] != "thread/inject_items"));
}

#[tokio::test]
async fn overflow_compacts_only_older_turns_on_source_before_switching() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = connect(&dir,r#"
receive
echo '{"id":3,"result":{"defaultProviderId":"openai","data":[{"id":"deepseek"}]}}'
receive
echo '{"id":4,"result":{"thread":{"id":"b"},"modelProvider":"deepseek","model":"deepseek-flash"}}'
receive
echo '{"id":5,"result":{"thread":{"id":"summary"},"modelProvider":"openai","model":"gpt"}}'
receive
echo '{"id":6,"result":{}}'
receive
echo '{"method":"item/started","params":{"threadId":"summary","item":{"type":"contextCompaction"}}}'
echo '{"id":7,"result":{}}'
echo '{"method":"rawResponseItem/completed","params":{"threadId":"other","item":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"ignore"}]}}}'
echo '{"method":"rawResponseItem/completed","params":{"threadId":"summary","item":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"use Rust"}]}}}'
echo '{"method":"item/completed","params":{"threadId":"summary","item":{"type":"contextCompaction"}}}'
receive
echo '{"id":8,"result":{}}'
receive
echo '{"id":9,"result":{}}'
receive
echo '{"id":10,"result":{}}'
"#).await;
    session.history.begin("original request".into());
    session.history.finish(&"a".repeat(140000));
    session.history.begin("latest request".into());
    session.history.finish(&"b".repeat(140000));
    session
        .set_model(choose("deepseek", "deepseek-flash"), None)
        .await
        .unwrap();
    assert_eq!(
        session.next_event().await.unwrap()["params"]["threadId"],
        "other"
    );
    session.shutdown().await.unwrap();
    let r = requests(&dir);
    assert_eq!(r[5]["params"]["modelProvider"], "openai");
    assert_eq!(
        r[6]["params"]["items"][0]["content"][0]["text"],
        "original request"
    );
    assert_eq!(r[6]["params"]["items"].as_array().unwrap().len(), 2);
    assert_eq!(r[7]["method"], "thread/compact/start");
    assert_eq!(r[8]["params"]["threadId"], "summary");
    assert_eq!(r[9]["params"]["threadId"], "b");
    let items = &r[9]["params"]["items"];
    assert_eq!(items.as_array().unwrap().len(), 3);
    assert_eq!(
        items[0]["content"][0]["text"],
        "[Earlier conversation summary]\nuse Rust"
    );
    assert_eq!(items[1]["content"][0]["text"], "latest request");
}

#[tokio::test]
async fn permission_changes_preserve_history_and_follow_new_chats() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = connect(&dir, r#"
receive
echo '{"id":3,"result":{}}'
receive
echo '{"id":4,"error":{"code":-32600,"message":"refused"}}'
receive
echo '{"id":5,"result":{"thread":{"id":"fresh"},"modelProvider":"openai","model":"gpt","activePermissionProfile":{"id":"custom"},"sandbox":{"type":"readOnly"},"approvalPolicy":"untrusted"}}'
receive
echo '{"id":6,"result":{}}'
receive
echo '{"id":7,"result":{}}'
"#).await;
    session.history.begin("question".into());
    session.history.finish("answer");
    session
        .set_permissions(Permissions::Workspace)
        .await
        .unwrap();
    assert!(
        session
            .set_permissions(Permissions::AllowAll)
            .await
            .is_err()
    );
    assert_eq!(session.info().permissions, Some(Permissions::Workspace));
    assert_eq!(session.history.items().len(), 2);
    session
        .new_chat(session.info().selection(), None)
        .await
        .unwrap();
    assert_eq!(session.info().permissions, Some(Permissions::Workspace));
    session.shutdown().await.unwrap();

    let r = requests(&dir);
    assert_eq!(r[3]["params"]["threadId"], "a");
    assert_eq!(r[4]["params"]["threadId"], "a");
    assert_eq!(r[6]["params"]["threadId"], "fresh");
    assert_eq!(
        r[6]["params"]["sandboxPolicy"],
        r[3]["params"]["sandboxPolicy"]
    );
    assert_eq!(r[7]["method"], "thread/unsubscribe");
}

#[tokio::test]
async fn allow_all_follows_provider_switches() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = connect(&dir, r#"
receive
echo '{"id":3,"result":{}}'
receive
echo '{"id":4,"result":{"defaultProviderId":"openai","data":[{"id":"deepseek"}]}}'
receive
echo '{"id":5,"result":{"thread":{"id":"b","modelProvider":"deepseek"},"model":"deepseek-flash","approvalPolicy":"on-request","sandbox":{"type":"workspaceWrite","writableRoots":["/extra"]}}}'
receive
echo '{"id":6,"result":{}}'
receive
echo '{"id":7,"result":{}}'
"#).await;
    session
        .set_permissions(Permissions::AllowAll)
        .await
        .unwrap();
    session
        .set_model(choose("deepseek", "deepseek-flash"), None)
        .await
        .unwrap();
    assert_eq!(session.info().permissions, Some(Permissions::AllowAll));
    session.shutdown().await.unwrap();
    let r = requests(&dir);
    assert_eq!(
        r[6]["params"],
        json!({
            "threadId":"b","sandboxPolicy":{"type":"dangerFullAccess"},"approvalPolicy":"never"
        })
    );
}

#[tokio::test]
async fn reported_permissions_are_displayed_without_overriding_new_thread_defaults() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = connect(&dir, r#"
receive
echo '{"id":3,"result":{"thread":{"id":"b"},"modelProvider":"openai","model":"gpt","sandbox":{"type":"readOnly"},"approvalPolicy":"on-request"}}'
receive
echo '{"id":4,"result":{}}'
"#).await;
    session.notification("thread/settings/updated", &json!({
        "threadId":"a",
        "threadSettings":{"model":"gpt","sandboxPolicy":{"type":"dangerFullAccess"},"approvalPolicy":"never"}
    }), None).unwrap();
    assert_eq!(session.info().permissions, Some(Permissions::AllowAll));
    session
        .new_chat(session.info().selection(), None)
        .await
        .unwrap();
    assert_eq!(session.info().permissions, Some(Permissions::ReadOnly));
    session.shutdown().await.unwrap();
    assert_eq!(requests(&dir)[4]["method"], "thread/unsubscribe");
}

#[tokio::test]
async fn generated_image_uses_only_completed_saved_path_and_can_finish_without_text() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = connect(&dir, "").await;
    session.history.begin("draw".into());
    let mut event =
        |method, params: Value| session.notification(method, &params, Some("1")).unwrap();
    let mut image = json!({"threadId":"a","turnId":"1","item":{
        "type":"imageGeneration","id":"img","status":"completed",
        "savedPath":"/tmp/out.png","result":"private bytes","revisedPrompt":"private prompt"
    }});
    assert!(matches!(
        event("item/started", image.clone()),
        Some(Update::Activity {
            activity: Activity::Tool(_),
            state: ActivityState::Running,
            ..
        })
    ));
    let mut failed = image.clone();
    failed["item"]["failure"] = json!({"message":"error"});
    assert!(matches!(
        event("item/completed", failed),
        Some(Update::Activity {
            activity: Activity::Tool(_),
            state: ActivityState::Failed,
            ..
        })
    ));
    assert!(
        matches!(event("item/completed", image.clone()), Some(Update::Activity {
        activity: Activity::GeneratedImage(path), state: ActivityState::Completed, ..
    }) if path == "/tmp/out.png")
    );
    image["item"]["savedPath"] = Value::Null;
    assert!(
        matches!(event("item/completed", image), Some(Update::Activity {
        activity: Activity::Tool(label), ..
    }) if label == "Generate image")
    );
    assert!(
        matches!(event("turn/completed", json!({"threadId":"a","turn":{"id":"1","status":"completed"}})),
        Some(Update::Finished(Ok(answer))) if answer == "/tmp/out.png")
    );
    assert!(!format!("{:?}", session.history.items()).contains("private"));
    session.shutdown().await.unwrap();
}
