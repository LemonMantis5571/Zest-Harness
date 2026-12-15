//! Claude Code's `can_use_tool` control channel.
//!
//! The CLI asks permission over its own stdout/stdin control protocol when it is
//! started with `--permission-prompt-tool stdio`. Without that flag it decides
//! locally and simply denies whatever it cannot auto-approve, which is why a
//! driver that only sets `--input-format stream-json` never sees a request.
//! `--input-format stream-json` also means the prompt is a JSON user message on
//! stdin, not an argv leftover — and an inbound `initialize` control request
//! has to be acknowledged or the CLI sits idle.
//!
//! This module is the translation layer and nothing else: request in, decision
//! out. Process lifetime lives in [`super::session::JsonlProcess`] and the turn
//! loop in [`super::claude_code`].
//!
//! # Failing closed
//!
//! Every path that cannot reach a human answers `deny`. A missing host, a
//! request without an id, a tool nobody mapped — all deny, because the
//! alternative is a coding agent editing a repository with nobody watching. That
//! is deliberately the opposite of the ACP permission path, which auto-selects
//! the first allow option when no host is attached.

use std::path::Path;
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

use super::{ProviderCommandRequest, ProviderFileChangeRequest, ProviderInteractionHost};
use crate::tools::approval::{
    ApprovalDecision, ApprovalMode, ApprovalPolicy, PolicyOutcome, ToolRisk,
};
use crate::tools::project::ProjectRoot;
use crate::tools::sensitive::{is_sensitive_path, write_risk};
use crate::tools::write_file::bounded_unified_diff;

/// Cap on a rendered diff handed to the approval card.
const MAX_DIFF_BYTES: usize = 64 * 1024;

/// What the CLI is asking to do, in zest's vocabulary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ToolPermissionRequest {
    /// Correlates the response. The CLI rejects an answer that omits it.
    pub request_id: String,
    pub tool_name: String,
    /// The CLI's own short label, typically a file name.
    pub description: Option<String>,
    pub input: Value,
}

impl ToolPermissionRequest {
    /// Read a `can_use_tool` control request. `None` when this is not one.
    pub(crate) fn parse(message: &Value) -> Option<Self> {
        if message.get("type").and_then(Value::as_str) != Some("control_request") {
            return None;
        }
        let request = message.get("request")?;
        if request.get("subtype").and_then(Value::as_str) != Some("can_use_tool") {
            return None;
        }
        // A request with no id is unanswerable: the CLI correlates purely on it,
        // so inventing one would resolve some other prompt.
        let request_id = message.get("request_id")?.as_str()?.to_string();
        Some(Self {
            request_id,
            tool_name: request
                .get("tool_name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            description: request
                .get("description")
                .and_then(Value::as_str)
                .map(str::to_string),
            input: request.get("input").cloned().unwrap_or(Value::Null),
        })
    }

    fn field(&self, key: &str) -> Option<&str> {
        self.input.get(key).and_then(Value::as_str)
    }
}

/// Which approval surface a tool belongs on.
///
/// Keyed on behaviour rather than on an allow-list: an unrecognised name — a new
/// built-in, or any `mcp__*` tool from a server zest knows nothing about — lands
/// on the command surface and is asked about, never permitted by omission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Surface {
    Command(ToolRisk),
    FileChange,
}

pub(crate) fn surface_for(tool_name: &str) -> Surface {
    match tool_name {
        "Write" | "Edit" | "MultiEdit" | "NotebookEdit" => Surface::FileChange,
        "Bash" | "BashOutput" | "KillShell" => Surface::Command(ToolRisk::Exec),
        "Read" | "Glob" | "Grep" | "WebFetch" | "WebSearch" => Surface::Command(ToolRisk::Read),
        _ => Surface::Command(ToolRisk::Exec),
    }
}

/// Risk the session policy sees. Reads and writes of credential-looking files
/// stay gated.
pub(crate) fn risk_for(request: &ToolPermissionRequest) -> ToolRisk {
    match surface_for(&request.tool_name) {
        Surface::FileChange => write_risk(
            request
                .field("file_path")
                .or_else(|| request.field("notebook_path"))
                .unwrap_or(""),
        ),
        Surface::Command(ToolRisk::Read) => {
            let path = request
                .field("file_path")
                .or_else(|| request.field("notebook_path"))
                .unwrap_or("");
            if is_sensitive_path(path) {
                ToolRisk::Sensitive
            } else {
                ToolRisk::Read
            }
        }
        Surface::Command(risk) => risk,
    }
}

/// What a session grant keys on: a path, a command, or the card summary.
pub(crate) fn grant_target(request: &ToolPermissionRequest, path: &str, summary: &str) -> String {
    if !path.is_empty() {
        return path.to_string();
    }
    match request.tool_name.as_str() {
        "Bash" => request.field("command").unwrap_or(summary).to_string(),
        "WebFetch" => request.field("url").unwrap_or(summary).to_string(),
        "Read" | "Write" | "Edit" | "MultiEdit" | "NotebookEdit" => request
            .field("file_path")
            .or_else(|| request.field("notebook_path"))
            .unwrap_or(summary)
            .to_string(),
        _ => summary.to_string(),
    }
}

/// Consult the session policy before drawing a card. No policy still lets
/// ordinary reads through — that is how native Zest tools already behave.
pub(crate) fn preview_permission(
    policy: Option<&Arc<Mutex<ApprovalPolicy>>>,
    tool_name: &str,
    target: &str,
    risk: ToolRisk,
    auto_eligible: bool,
) -> PolicyOutcome {
    if let Some(policy) = policy {
        if let Ok(guard) = policy.lock() {
            return guard.decide(tool_name, target, risk, auto_eligible);
        }
    }
    ApprovalPolicy::new(ApprovalMode::Manual).decide(tool_name, target, risk, auto_eligible)
}

/// Close the card an approval drew. A bridge that mints its own approval id
/// (Codex, Cursor, the secret guard) gets no later item under that id, so
/// without this the card stayed `awaiting_approval` after the user decided.
pub(crate) fn settle_card(
    on_event: &mut (dyn for<'a> FnMut(super::StreamEvent<'a>) + Send),
    tool_name: &str,
    approval_id: &str,
    subject: &str,
    allowed: bool,
) {
    let verdict = if allowed { "Allowed" } else { "Denied" };
    let summary = if subject.is_empty() {
        verdict.to_string()
    } else {
        format!("{verdict}: {subject}")
    };
    on_event(super::StreamEvent::ToolCallResult {
        name: tool_name,
        id: approval_id,
        summary: &summary,
        is_error: !allowed,
        path: None,
        diff: None,
        metadata: None,
    });
}

/// "Allow for session" on a command-class tool covers the next string too.
/// File edits stay per-path: approving `notes.txt` is not approving `.env`.
pub(crate) fn remember_session_grant(
    policy: &mut ApprovalPolicy,
    surface: Surface,
    tool_name: &str,
    target: &str,
) {
    match surface {
        Surface::FileChange => policy.trust(tool_name, target),
        Surface::Command(_) => policy.trust_tool(tool_name),
    }
}

/// The JSON user message `--input-format stream-json` waits for on stdin.
///
/// Observed shape from Claude Code 2.1.x hosts: a `user` envelope, not the
/// prompt as a raw argv string. `session_id` is empty in stdio / `--print` mode.
pub(crate) fn stream_json_user_message(prompt: &str) -> Value {
    json!({
        "type": "user",
        "message": {
            "role": "user",
            "content": prompt,
        },
        "parent_tool_use_id": Value::Null,
        "session_id": "",
    })
}

/// An inbound `initialize` handshake. `None` when this is not one, or when it
/// has no id to correlate a reply on.
pub(crate) fn initialize_request_id(message: &Value) -> Option<&str> {
    if message.get("type").and_then(Value::as_str) != Some("control_request") {
        return None;
    }
    let request = message.get("request")?;
    if request.get("subtype").and_then(Value::as_str) != Some("initialize") {
        return None;
    }
    message.get("request_id").and_then(Value::as_str)
}

/// Acknowledge an inbound initialize so the CLI continues the turn.
pub(crate) fn initialize_response(request_id: &str) -> Value {
    json!({
        "type": "control_response",
        "response": {
            "subtype": "success",
            "request_id": request_id,
            "response": {},
        },
    })
}

/// An error answer to a control request Zest does not handle.
///
/// Claude Code waits for an answer to every control request it sends. One
/// left unanswered (a `hook_callback`, an `mcp_message`, a subtype added in a
/// later release) held the turn until the silence limit. `None` when the
/// message is not a control request, or has no id to answer.
pub(crate) fn unhandled_request_response(message: &Value) -> Option<Value> {
    if message.get("type").and_then(Value::as_str) != Some("control_request") {
        return None;
    }
    let request_id = message.get("request_id")?.as_str()?;
    let subtype = message
        .get("request")
        .and_then(|request| request.get("subtype"))
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    Some(json!({
        "type": "control_response",
        "response": {
            "subtype": "error",
            "request_id": request_id,
            "error": format!("Zest does not handle the `{subtype}` control request."),
        },
    }))
}

/// Asks the CLI to end the turn in progress: the `interrupt` control request
/// the Agent SDK sends for its own `interrupt()`.
pub(crate) fn interrupt_request(request_id: &str) -> Value {
    json!({
        "type": "control_request",
        "request_id": request_id,
        "request": { "subtype": "interrupt" },
    })
}

/// The decision, in the shape the CLI's schema accepts.
///
/// `message` is mandatory on a deny — the CLI rejects a `deny` without one — and
/// it reaches the model verbatim as the tool result, so it is worth writing for
/// the model rather than for a human reading a dialog.
pub(crate) fn control_response(request_id: &str, allowed: bool, deny_reason: &str) -> Value {
    let decision = if allowed {
        json!({ "behavior": "allow" })
    } else {
        json!({ "behavior": "deny", "message": deny_reason })
    };
    json!({
        "type": "control_response",
        "response": {
            "subtype": "success",
            "request_id": request_id,
            "response": decision,
        },
    })
}

/// A one-line summary for the approval card.
pub(crate) fn summarize(request: &ToolPermissionRequest) -> String {
    let detail = match request.tool_name.as_str() {
        "Bash" => request.field("command").map(str::to_string),
        "Read" | "Write" | "Edit" | "MultiEdit" | "NotebookEdit" => request
            .field("file_path")
            .or_else(|| request.field("notebook_path"))
            .map(str::to_string),
        "Grep" => request.field("pattern").map(|p| format!("pattern {p}")),
        "Glob" => request.field("pattern").map(str::to_string),
        "WebFetch" => request.field("url").map(str::to_string),
        _ => None,
    };
    let detail = detail
        .or_else(|| request.description.clone())
        .unwrap_or_default();
    if detail.is_empty() {
        format!("Claude Code requested {}", request.tool_name)
    } else {
        format!("{}: {detail}", request.tool_name)
    }
}

/// Render the change a write-class tool is proposing, as a unified diff.
///
/// The CLI sends no diff, so zest builds one against the file on disk. The path
/// is resolved through [`ProjectRoot`] first: it arrives as model output, and a
/// request naming something outside the project is reported on the card rather
/// than read anyway to render a nicer diff.
pub(crate) fn render_diff(root: &Path, request: &ToolPermissionRequest) -> (String, String) {
    let raw = request
        .field("file_path")
        .or_else(|| request.field("notebook_path"))
        .unwrap_or_default();
    let Ok(project) = ProjectRoot::new(root) else {
        return (raw.to_string(), String::new());
    };
    let Ok(resolved) = project.resolve(raw) else {
        return (
            raw.to_string(),
            format!("(no diff: {raw} is not inside this project)\n"),
        );
    };
    let relative = project.relativize(&resolved);
    let existed = resolved.is_file();
    let old = if existed {
        std::fs::read_to_string(&resolved).unwrap_or_default()
    } else {
        String::new()
    };

    let new = match request.tool_name.as_str() {
        "Write" => request.field("content").unwrap_or_default().to_string(),
        "Edit" => match (request.field("old_string"), request.field("new_string")) {
            (Some(from), Some(to)) => {
                let replace_all = request
                    .input
                    .get("replace_all")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if replace_all {
                    old.replace(from, to)
                } else {
                    old.replacen(from, to, 1)
                }
            }
            _ => return (relative, String::new()),
        },
        // MultiEdit and notebook edits carry shapes this renderer does not
        // reconstruct. The card still names the path and the tool; it simply
        // does not claim to show the change.
        _ => return (relative, String::new()),
    };

    let mut diff = bounded_unified_diff(&relative, &old, &new, existed);
    if diff.len() > MAX_DIFF_BYTES {
        diff = crate::bounded::ends_within(&diff, MAX_DIFF_BYTES, |omitted| {
            format!("\n[... {omitted} bytes of diff omitted ...]\n")
        })
        .unwrap_or(diff);
    }
    (relative, diff)
}

/// Register the waiter before the card is drawn. Native tools do this; doing
/// it after left a window where Allow hit "no pending approval" and the card
/// retired as expired.
pub(crate) async fn prepare_approval(
    host: Option<&Arc<dyn ProviderInteractionHost>>,
    approval_id: &str,
    surface: Surface,
) {
    let Some(host) = host else {
        return;
    };
    match surface {
        Surface::FileChange => host.prepare_file_change_approval(approval_id).await,
        Surface::Command(_) => host.prepare_command_approval(approval_id).await,
    }
}

/// Ask the front-end, or deny when there is nobody to ask.
///
/// The waiter must already have been registered with [`prepare_approval`].
pub(crate) async fn decide(
    host: Option<&Arc<dyn ProviderInteractionHost>>,
    approval_id: &str,
    surface: Surface,
    path: String,
    summary: String,
    diff: String,
) -> ApprovalDecision {
    let Some(host) = host else {
        return ApprovalDecision::Deny;
    };
    match surface {
        Surface::FileChange => {
            host.decide_file_change(ProviderFileChangeRequest {
                approval_id: approval_id.to_string(),
                path: Some(path),
                diff: (!diff.is_empty()).then_some(diff),
                reason: Some(summary),
            })
            .await
        }
        Surface::Command(_) => {
            host.decide_command(ProviderCommandRequest {
                approval_id: approval_id.to_string(),
                command: summary,
                cwd: (!path.is_empty()).then_some(path),
                reason: None,
            })
            .await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(tool: &str, input: Value) -> ToolPermissionRequest {
        ToolPermissionRequest {
            request_id: "req-1".into(),
            tool_name: tool.into(),
            description: None,
            input,
        }
    }

    /// The exact envelope observed from claude 2.1.220.
    #[test]
    fn a_can_use_tool_request_is_parsed_from_the_observed_envelope() {
        let message = json!({
            "type": "control_request",
            "request_id": "8fbabe69-0828-416f-9688-a4a9c10079aa",
            "request": {
                "subtype": "can_use_tool",
                "tool_name": "Edit",
                "display_name": "Edit",
                "description": "notes.txt",
                "tool_use_id": "toolu_01F2",
                "input": { "file_path": "notes.txt", "old_string": "a", "new_string": "b" },
            },
        });
        let parsed = ToolPermissionRequest::parse(&message).expect("a can_use_tool request");
        assert_eq!(parsed.request_id, "8fbabe69-0828-416f-9688-a4a9c10079aa");
        assert_eq!(parsed.tool_name, "Edit");
        assert_eq!(parsed.description.as_deref(), Some("notes.txt"));
    }

    #[test]
    fn anything_that_is_not_a_can_use_tool_request_is_ignored() {
        for other in [
            json!({ "type": "assistant", "message": {} }),
            json!({ "type": "control_request", "request_id": "x",
                    "request": { "subtype": "initialize" } }),
            // No id to correlate on: unanswerable, so not a request we accept.
            json!({ "type": "control_request",
                    "request": { "subtype": "can_use_tool", "tool_name": "Edit" } }),
        ] {
            assert!(ToolPermissionRequest::parse(&other).is_none(), "{other}");
        }
    }

    #[test]
    fn an_initialize_request_with_an_id_is_acknowledged() {
        let message = json!({
            "type": "control_request",
            "request_id": "init-1",
            "request": { "subtype": "initialize" },
        });
        assert_eq!(initialize_request_id(&message), Some("init-1"));
        let reply = initialize_response("init-1");
        assert_eq!(reply["type"], "control_response");
        assert_eq!(reply["response"]["request_id"], "init-1");
        assert_eq!(reply["response"]["subtype"], "success");
    }

    #[test]
    fn initialize_without_an_id_is_unanswerable() {
        let message = json!({
            "type": "control_request",
            "request": { "subtype": "initialize" },
        });
        assert!(initialize_request_id(&message).is_none());
    }

    #[test]
    fn stream_json_user_message_is_a_user_envelope() {
        let message = stream_json_user_message("inspect the loader");
        assert_eq!(message["type"], "user");
        assert_eq!(message["message"]["role"], "user");
        assert_eq!(message["message"]["content"], "inspect the loader");
    }

    #[test]
    fn an_unknown_tool_falls_back_to_asking_rather_than_allowing() {
        for unknown in ["mcp__github__create_pr", "SomeFutureTool", ""] {
            assert_eq!(
                surface_for(unknown),
                Surface::Command(ToolRisk::Exec),
                "{unknown} should still be asked about"
            );
        }
        assert_eq!(surface_for("Edit"), Surface::FileChange);
        assert_eq!(surface_for("Bash"), Surface::Command(ToolRisk::Exec));
        assert_eq!(surface_for("Read"), Surface::Command(ToolRisk::Read));
    }

    #[test]
    fn a_deny_always_carries_the_message_the_cli_requires() {
        let denied = control_response("req-1", false, "the user declined this edit");
        let decision = &denied["response"]["response"];
        assert_eq!(decision["behavior"], "deny");
        assert_eq!(decision["message"], "the user declined this edit");
        assert_eq!(denied["response"]["request_id"], "req-1");
        assert_eq!(denied["response"]["subtype"], "success");

        // An allow carries no message, and must not invent one.
        let allowed = control_response("req-1", true, "unused");
        assert_eq!(allowed["response"]["response"]["behavior"], "allow");
        assert!(allowed["response"]["response"].get("message").is_none());
    }

    #[test]
    fn an_edit_renders_a_diff_against_the_file_on_disk() {
        let dir = crate::fsutil::ScratchDir::new("zest-cc-diff-");
        std::fs::write(dir.join("notes.txt"), "first line\n").unwrap();

        let (path, diff) = render_diff(
            &dir,
            &request(
                "Edit",
                json!({ "file_path": "notes.txt", "old_string": "first line",
                        "new_string": "first line\nhello" }),
            ),
        );
        assert_eq!(path, "notes.txt");
        assert!(diff.contains("+hello"), "{diff}");
        assert!(diff.contains("--- a/notes.txt"), "{diff}");
    }

    #[test]
    fn a_path_outside_the_project_is_reported_instead_of_read() {
        let dir = crate::fsutil::ScratchDir::new("zest-cc-esc-");

        let (_, diff) = render_diff(
            &dir,
            &request(
                "Write",
                json!({ "file_path": "../../../../etc/passwd", "content": "x" }),
            ),
        );
        assert!(diff.contains("not inside this project"), "{diff}");
        assert!(!diff.contains("root:"), "the file must not have been read");
    }

    #[test]
    fn a_summary_names_the_tool_and_its_target() {
        assert_eq!(
            summarize(&request("Bash", json!({ "command": "cargo test" }))),
            "Bash: cargo test"
        );
        assert_eq!(
            summarize(&request("Edit", json!({ "file_path": "src/main.rs" }))),
            "Edit: src/main.rs"
        );
        // Nothing recognisable still produces something a card can render.
        assert_eq!(
            summarize(&request("mcp__x__y", json!({}))),
            "Claude Code requested mcp__x__y"
        );
    }

    #[tokio::test]
    async fn with_no_host_every_request_is_denied_without_awaiting_anything() {
        for surface in [
            Surface::FileChange,
            Surface::Command(ToolRisk::Exec),
            Surface::Command(ToolRisk::Read),
        ] {
            let decision = decide(
                None,
                "approval-1",
                surface,
                "notes.txt".into(),
                "Edit: notes.txt".into(),
                String::new(),
            )
            .await;
            assert_eq!(
                decision,
                ApprovalDecision::Deny,
                "a headless turn must not self-approve {surface:?}"
            );
        }
    }

    #[test]
    fn auto_mode_does_not_ask_about_ordinary_reads() {
        let policy = ApprovalPolicy::new(ApprovalMode::Auto);
        let locked = Arc::new(Mutex::new(policy));
        assert_eq!(
            preview_permission(
                Some(&locked),
                "Read",
                r"C:\Users\brite\AppData\Local\Temp\frutiger-aero.png",
                ToolRisk::Read,
                false,
            ),
            PolicyOutcome::Allow
        );
        assert_eq!(
            preview_permission(
                Some(&locked),
                "WebFetch",
                "https://example.com",
                ToolRisk::Read,
                false,
            ),
            PolicyOutcome::Allow
        );
        assert_eq!(
            preview_permission(
                Some(&locked),
                "Bash",
                "curl example.com",
                ToolRisk::Exec,
                false,
            ),
            PolicyOutcome::Ask
        );
    }

    #[test]
    fn a_session_allow_on_read_covers_the_next_path() {
        let mut policy = ApprovalPolicy::new(ApprovalMode::Manual);
        remember_session_grant(
            &mut policy,
            Surface::Command(ToolRisk::Read),
            "Read",
            r"C:\temp\a.png",
        );
        assert_eq!(
            policy.decide("Read", r"C:\temp\b.png", ToolRisk::Sensitive, false),
            PolicyOutcome::Allow
        );
    }

    #[test]
    fn a_session_allow_on_an_edit_stays_on_that_path() {
        let mut policy = ApprovalPolicy::new(ApprovalMode::Manual);
        remember_session_grant(&mut policy, Surface::FileChange, "Edit", "notes.txt");
        assert_eq!(
            policy.decide("Edit", "notes.txt", ToolRisk::Write, false),
            PolicyOutcome::Allow
        );
        assert_eq!(
            policy.decide("Edit", "secrets.env", ToolRisk::Write, false),
            PolicyOutcome::Ask
        );
    }

    #[test]
    fn reading_a_credentials_file_is_sensitive() {
        assert_eq!(
            risk_for(&request(
                "Read",
                json!({ "file_path": r"C:\Users\brite\.claude\.credentials.json" }),
            )),
            ToolRisk::Sensitive
        );
        assert_eq!(
            risk_for(&request(
                "Read",
                json!({ "file_path": r"C:\Temp\frutiger-aero.png" }),
            )),
            ToolRisk::Read
        );
    }

    #[test]
    fn editing_a_credentials_file_is_sensitive() {
        assert_eq!(
            risk_for(&request("Edit", json!({ "file_path": "/repo/.env" }))),
            ToolRisk::Sensitive
        );
        assert_eq!(
            risk_for(&request("Write", json!({ "file_path": "/repo/notes.txt" }))),
            ToolRisk::Write
        );
    }
}
