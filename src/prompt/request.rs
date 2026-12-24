//! The subset of v2 server requests that TurtleShell can present to a person.
use serde::Deserialize;
use serde_json::Value;

use crate::rpc::RequestId;

#[derive(Deserialize)]
pub(super) struct ServerRequest {
    pub id: RequestId,
    #[serde(flatten)]
    pub body: Request,
}

#[derive(Deserialize)]
#[serde(tag = "method", content = "params", rename_all_fields = "camelCase")]
pub(super) enum Request {
    #[serde(rename = "item/commandExecution/requestApproval")]
    Command {
        kind: Option<String>,
        available_decisions: Option<Vec<Value>>,
        command: Option<String>,
        network_approval_context: Option<Value>,
        cwd: Option<String>,
        environment_id: Option<String>,
        additional_permissions: Option<Value>,
        reason: Option<String>,
    },
    #[serde(rename = "item/fileChange/requestApproval")]
    FileChange {
        thread_id: String,
        item_id: String,
        reason: Option<String>,
        grant_root: Option<String>,
    },
    #[serde(rename = "item/permissions/requestApproval")]
    Permissions {
        cwd: String,
        environment_id: Option<String>,
        reason: Option<String>,
        permissions: serde_json::Map<String, Value>,
    },
    #[serde(rename = "item/tool/requestUserInput")]
    UserInput { questions: Vec<Question> },
    #[serde(rename = "mcpServer/elicitation/request")]
    Elicitation {
        server_name: String,
        #[serde(flatten)]
        request: Elicitation,
    },
}

#[derive(Deserialize)]
#[serde(tag = "mode", rename_all_fields = "camelCase")]
pub(super) enum Elicitation {
    #[serde(rename = "url")]
    Url { message: String, url: String },
    #[serde(rename = "form", alias = "openai/form", alias = "openaiForm")]
    Form {
        message: String,
        requested_schema: Value,
        #[serde(rename = "_meta")]
        meta: Option<Value>,
    },
    #[serde(rename = "openai/userVerification")]
    UserVerification {
        title: String,
        description: String,
        challenge: String,
    },
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Question {
    pub id: String,
    pub header: String,
    pub question: String,
    #[serde(default)]
    pub is_secret: bool,
    pub options: Option<Vec<Choice>>,
}

#[derive(Deserialize)]
pub(super) struct Choice {
    pub label: String,
    pub description: String,
}

#[derive(Deserialize)]
pub struct FileUpdateChange {
    pub path: String,
    pub kind: Value,
    pub diff: String,
}
