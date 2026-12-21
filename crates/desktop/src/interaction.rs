//! One reply channel belongs to one prompt in one chat. Dropping a card denies it.
use crate::bridge::{Ev, EvKind};
use futures::channel::mpsc::UnboundedSender;
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::sync::oneshot;
use zest_core::*;

pub enum Request {
    Approval {
        computer_id: Option<String>,
        title: String,
        preview: String,
        allow_session: bool,
    },
    Question {
        prompt: String,
        choices: Vec<String>,
        multiple: bool,
    },
}

pub enum Response {
    Allow,
    AllowSession,
    Deny,
    Answer(Vec<String>),
}

pub struct Card {
    pub request: Request,
    pub reply: oneshot::Sender<Response>,
    pub selected: Vec<String>,
}

pub struct Interactions {
    pub events: UnboundedSender<Ev>,
    pub policy: Arc<Mutex<ApprovalPolicy>>,
    // One host per turn. Serialize prompts so a denial covers queued observations too.
    pub computer_denied: tokio::sync::Mutex<bool>,
    pub live_computer: Option<std::sync::Weak<str>>,
}

impl Interactions {
    async fn ask(&self, request: Request) -> Response {
        let (reply, receiver) = oneshot::channel();
        let card = Card {
            request,
            reply,
            selected: Vec::new(),
        };
        if self
            .events
            .unbounded_send(Ev {
                at: Instant::now(),
                kind: EvKind::Card(card),
            })
            .is_err()
        {
            return Response::Deny;
        }
        receiver.await.unwrap_or(Response::Deny)
    }

    async fn decide_approval(
        &self,
        title: String,
        preview: String,
        allow_session: bool,
        computer_id: Option<String>,
    ) -> ApprovalDecision {
        match self
            .ask(Request::Approval {
                computer_id,
                title,
                preview,
                allow_session,
            })
            .await
        {
            Response::Allow => ApprovalDecision::AllowOnce,
            Response::AllowSession if allow_session => ApprovalDecision::AllowSession,
            Response::AllowSession => ApprovalDecision::AllowOnce,
            _ => ApprovalDecision::Deny,
        }
    }

    async fn question(
        &self,
        prompt: String,
        choices: Vec<String>,
        multiple: bool,
    ) -> Option<Vec<String>> {
        match self
            .ask(Request::Question {
                prompt,
                choices,
                multiple,
            })
            .await
        {
            Response::Answer(answers) if !answers.is_empty() => Some(answers),
            _ => None,
        }
    }
}

#[async_trait::async_trait]
impl Approver for Interactions {
    async fn decide(&self, req: &ApprovalRequest) -> ApprovalDecision {
        let mut denied = if req.tool_name == "computer" {
            // Plan has already blocked gated calls in the agent. Never add generic
            // session trust, even when the current connection authorized computer use.
            if let Some(grant) = &self.live_computer {
                let Some(app) = grant.upgrade() else {
                    return ApprovalDecision::Deny;
                };
                let target = req.preview.path.as_str();
                let reader = target.strip_prefix(app.as_ref()).is_some_and(|rest| {
                    rest.starts_with(" (send screenshot to ") && rest.ends_with(')')
                });
                return if req.risk == ToolRisk::Sensitive
                    && (target == app.as_ref() || reader)
                    && self
                        .policy
                        .lock()
                        .is_ok_and(|p| p.mode() != ApprovalMode::Plan)
                {
                    ApprovalDecision::AllowOnce
                } else {
                    ApprovalDecision::Deny
                };
            }
            let guard = self.computer_denied.lock().await;
            if *guard {
                return ApprovalDecision::Deny;
            }
            Some(guard)
        } else {
            None
        };
        let preview = format!(
            "{}\n{}\n{}",
            req.preview.path, req.preview.summary, req.preview.diff
        );
        let decision = self
            .decide_approval(
                format!("Allow {}? ({:?})", req.tool_name, req.risk),
                preview,
                req.risk != ToolRisk::Sensitive,
                denied.as_ref().map(|_| req.approval_id.clone()),
            )
            .await;
        if let Some(flag) = denied.as_mut() {
            **flag = decision == ApprovalDecision::Deny;
        }
        decision
    }
}

#[async_trait::async_trait]
impl Questioner for Interactions {
    async fn answer(&self, req: &QuestionRequest) -> std::result::Result<String, String> {
        self.question(req.prompt.clone(), req.choices.clone(), req.multiple)
            .await
            .map(|answers| answers.join("\n"))
            .ok_or_else(|| "Question dismissed".into())
    }
}

#[async_trait::async_trait]
impl ProviderInteractionHost for Interactions {
    fn approval_policy(&self) -> Option<Arc<Mutex<ApprovalPolicy>>> {
        Some(self.policy.clone())
    }

    async fn decide_command(&self, req: ProviderCommandRequest) -> ApprovalDecision {
        self.decide_approval(
            "Allow command?".into(),
            format!(
                "{}\n{}\n{}",
                req.cwd.unwrap_or_default(),
                req.command,
                req.reason.unwrap_or_default()
            ),
            true,
            None,
        )
        .await
    }

    async fn decide_file_change(&self, req: ProviderFileChangeRequest) -> ApprovalDecision {
        let allow_session = req.path.as_deref().is_some_and(|p| {
            !p.is_empty() && tools::sensitive::write_risk(p) != ToolRisk::Sensitive
        });
        self.decide_approval(
            "Allow file change?".into(),
            format!(
                "{}\n{}\n{}",
                req.path.unwrap_or_default(),
                req.reason.unwrap_or_default(),
                req.diff.unwrap_or_default()
            ),
            allow_session,
            None,
        )
        .await
    }

    async fn answer_question(&self, req: ProviderQuestionRequest) -> Option<Vec<String>> {
        self.question(req.prompt, req.choices, req.multiple).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt;

    #[tokio::test]
    async fn live_connection_covers_only_its_computer_until_disconnect() {
        let (events, mut rx) = futures::channel::mpsc::unbounded();
        let grant = Arc::<str>::from("Monitor 1");
        let host = Interactions {
            events,
            policy: Arc::new(Mutex::new(ApprovalPolicy::new(ApprovalMode::Auto))),
            computer_denied: Default::default(),
            live_computer: Some(Arc::downgrade(&grant)),
        };
        let mut req = ApprovalRequest {
            approval_id: "a".into(),
            tool_name: "computer".into(),
            tool_call_id: "t".into(),
            risk: ToolRisk::Sensitive,
            preview: ApprovalPreview {
                path: "Monitor 1".into(),
                summary: "Background · Click".into(),
                diff: String::new(),
            },
        };
        assert_eq!(host.decide(&req).await, ApprovalDecision::AllowOnce);
        req.preview.path = "Monitor 1 (send screenshot to flash)".into();
        assert_eq!(host.decide(&req).await, ApprovalDecision::AllowOnce);
        req.preview.path = "Monitor 2".into();
        assert_eq!(host.decide(&req).await, ApprovalDecision::Deny);
        req.preview.path = "Monitor 1".into();
        host.policy.lock().unwrap().set_mode(ApprovalMode::Plan);
        assert_eq!(host.decide(&req).await, ApprovalDecision::Deny);
        host.policy.lock().unwrap().set_mode(ApprovalMode::Auto);
        drop(grant);
        assert_eq!(host.decide(&req).await, ApprovalDecision::Deny);
        assert!(rx.try_recv().is_err());
        req.tool_name = "bash".into();
        let answer = tokio::spawn(async move { host.decide(&req).await });
        let EvKind::Card(card) = rx.next().await.unwrap().kind else {
            panic!()
        };
        let _ = card.reply.send(Response::Deny);
        assert_eq!(answer.await.unwrap(), ApprovalDecision::Deny);
    }

    #[tokio::test]
    async fn declining_a_capture_blocks_other_computer_requests_this_turn_only() {
        let (events, mut rx) = futures::channel::mpsc::unbounded();
        let host = Interactions {
            events,
            policy: Arc::new(Mutex::new(ApprovalPolicy::new(ApprovalMode::Manual))),
            live_computer: None,
            computer_denied: Default::default(),
        };
        let mut request = ApprovalRequest {
            approval_id: "a1".into(),
            tool_name: "computer".into(),
            tool_call_id: "t1".into(),
            risk: ToolRisk::Sensitive,
            preview: ApprovalPreview {
                path: "Monitor 1".into(),
                summary: "Watch · Screenshot".into(),
                diff: String::new(),
            },
        };
        let answerer = tokio::spawn(async move {
            for expected in [Some("a1"), None] {
                let EvKind::Card(card) = rx.next().await.unwrap().kind else {
                    panic!()
                };
                let Request::Approval { computer_id, .. } = card.request else {
                    panic!()
                };
                let _ = card.reply.send(Response::Deny);
                assert_eq!(computer_id.as_deref(), expected);
            }
        });
        assert_eq!(host.decide(&request).await, ApprovalDecision::Deny);
        request.approval_id = "a2".into();
        request.preview.summary = "Watch · Snapshot".into();
        assert_eq!(host.decide(&request).await, ApprovalDecision::Deny);
        request.tool_name = "edit_file".into();
        assert_eq!(host.decide(&request).await, ApprovalDecision::Deny);
        answerer.await.unwrap();
    }

    #[tokio::test]
    async fn allow_session_grants_ordinary_requests_and_downgrades_sensitive_ones() {
        let (events, mut rx) = futures::channel::mpsc::unbounded();
        let host = Interactions {
            events,
            policy: Arc::new(Mutex::new(ApprovalPolicy::new(ApprovalMode::Manual))),
            live_computer: None,
            computer_denied: Default::default(),
        };

        let answerer = tokio::spawn(async move {
            while let Some(ev) = rx.next().await {
                if let EvKind::Card(card) = ev.kind {
                    let _ = card.reply.send(Response::AllowSession);
                }
            }
        });

        let write_decision = host
            .decide(&ApprovalRequest {
                approval_id: "a1".into(),
                tool_name: "edit_file".into(),
                tool_call_id: "t1".into(),
                risk: ToolRisk::Write,
                preview: ApprovalPreview {
                    path: "src/lib.rs".into(),
                    summary: "edit src/lib.rs".into(),
                    diff: String::new(),
                },
            })
            .await;
        assert_eq!(write_decision, ApprovalDecision::AllowSession);

        let sensitive_decision = host
            .decide(&ApprovalRequest {
                approval_id: "a2".into(),
                tool_name: "edit_file".into(),
                tool_call_id: "t2".into(),
                risk: ToolRisk::Sensitive,
                preview: ApprovalPreview {
                    path: ".env".into(),
                    summary: "edit .env".into(),
                    diff: String::new(),
                },
            })
            .await;
        assert_eq!(
            sensitive_decision,
            ApprovalDecision::AllowOnce,
            "sensitive secret files must never acquire a session grant"
        );

        let cmd_decision = host
            .decide_command(ProviderCommandRequest {
                approval_id: "c1".into(),
                command: "cargo build".into(),
                cwd: Some(".".into()),
                reason: None,
            })
            .await;
        assert_eq!(cmd_decision, ApprovalDecision::AllowSession);

        let env_file_decision = host
            .decide_file_change(ProviderFileChangeRequest {
                approval_id: "f1".into(),
                path: Some(".env".into()),
                diff: None,
                reason: None,
            })
            .await;
        assert_eq!(env_file_decision, ApprovalDecision::AllowOnce);

        drop(host);
        let _ = answerer.await;
    }
}
