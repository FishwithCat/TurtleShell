use std::{path::Path, sync::Arc, time::Duration};

use codex_code_mode::{
    CodeModeSessionProvider, ExecuteRequest, FunctionCallOutputContentItem,
    NoopCodeModeSessionDelegate, RuntimeResponse,
};
use codex_core::ProcessOwnedGrpcCodeModeSessionProvider;

#[tokio::test]
async fn codex_can_run_a_cell_with_the_host_beside_tsh() {
    let host = Path::new(env!("CARGO_BIN_EXE_tsh")).with_file_name(format!(
        "codex-code-mode-host{}",
        std::env::consts::EXE_SUFFIX
    ));
    let provider = ProcessOwnedGrpcCodeModeSessionProvider::with_host_program(host);
    tokio::time::timeout(Duration::from_secs(20), async {
        let session = provider.create_session().await.unwrap();
        let execution = session
            .execute(
                ExecuteRequest {
                    tool_call_id: "test".into(),
                    enabled_tools: vec![],
                    source: "text(6 * 7)".into(),
                    yield_time_ms: Some(5000),
                    max_output_tokens: None,
                },
                Arc::new(NoopCodeModeSessionDelegate),
                None,
            )
            .await
            .unwrap();
        let response = execution.initial_response().await.unwrap();
        let RuntimeResponse::Result {
            content_items,
            error_text: None,
            ..
        } = response
        else {
            panic!("unexpected host response: {response:?}");
        };
        assert_eq!(
            content_items,
            [FunctionCallOutputContentItem::InputText { text: "42".into() }]
        );
        session.shutdown().await.unwrap();
    })
    .await
    .expect("timed out running code mode");
}
