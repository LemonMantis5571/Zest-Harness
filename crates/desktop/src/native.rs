//! Native chat transport. The GPUI thread only sends commands. Zest's agent owns execution.
use crate::attachments::{self, AttachmentInput};
use crate::bridge::{Bridge, Cmd, Ev, EvKind};
use crate::interaction::Interactions;
use futures::channel::mpsc::{self, UnboundedSender};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use zest_core::*;

pub fn executor() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("native runtime")
    })
}

#[derive(Clone)]
pub struct Project {
    pub path: PathBuf,
    pub registry_dir: PathBuf,
    pub config_root: PathBuf,
    pub store: Arc<ThreadStore>,
    pub config: Config,
    pub ledger: Arc<Mutex<Ledger>>,
    pub jobs: Arc<JobRegistry>,
    pub delegations: Arc<zest_coordinator::DelegationCoordinator>,
    pub board_events: tokio::sync::watch::Receiver<()>,
    pub skills: Arc<SkillSet>,
    pub mcp: Vec<zest_core::McpSlash>,
    pub demo: bool,
    /// Providers that keep a process warm between turns (Codex's app-server), shared by the
    /// project's chats and stopped when the project closes.
    pub providers: Arc<zest_core::ProviderPool>,
}

impl Project {
    /// Reloads `zest.toml` and the MCP slash commands after a settings page edited them.
    /// Open chats keep the configuration they started with.
    pub fn reload_config(&mut self) -> Result<()> {
        if self.demo {
            return Ok(());
        }
        self.config = Config::find(&self.config_root)?;
        self.mcp = mcp_slashes(&self.config.mcp, &McpCatalog::load());
        Ok(())
    }

    pub fn open(path: PathBuf, demo: bool) -> Result<Self> {
        let registry_dir = if demo {
            path.join(".zest/demo-desktop")
        } else {
            dirs::config_dir().ok_or_else(|| error("Cannot find Zest configuration directory"))?.join("zest")
        };
        Self::open_with_registry(path, demo, registry_dir)
    }

    pub(super) fn open_with_registry(path: PathBuf, demo: bool, registry_dir: PathBuf) -> Result<Self> {
        let path = std::fs::canonicalize(path).map_err(error)?;
        if !path.is_dir() {
            return Err(HarnessError::Other("Choose a project directory".into()));
        }
        let config_root = zest_core::worktree_registry::config_root(&registry_dir, &path).map_err(error)?;
        let config = if demo {
            Config::parse("")?
        } else {
            Config::find(&config_root)?
        };
        static LIVE_LEDGER: OnceLock<Arc<Mutex<Ledger>>> = OnceLock::new();
        let ledger = if demo {
            Arc::new(Mutex::new(Ledger::load_from(
                path.join(".zest/demo-usage.json"),
            )))
        } else {
            LIVE_LEDGER
                .get_or_init(|| Arc::new(Mutex::new(Ledger::load())))
                .clone()
        };
        let mcp = if demo {
            Vec::new()
        } else {
            mcp_slashes(&config.mcp, &McpCatalog::load())
        };
        let skills = if demo {
            SkillSet::default()
        } else {
            SkillSet::discover()
        };
        let (notifier, board_events) = tokio::sync::watch::channel(());
        let delegations = zest_coordinator::DelegationCoordinator::with_runtime(
            ledger.clone(),
            Arc::new(zest_coordinator::TokioSpawner::from_handle(executor().handle().clone())),
            Arc::new(BoardNotifier(notifier)),
        ).with_lock_retention(zest_coordinator::LockRetention::WhileActive);
        Ok(Self {
            delegations: Arc::new(delegations),
            board_events,
            store: Arc::new(ThreadStore::open(&path)?),
            path,
            registry_dir,
            config_root,
            config,
            mcp,
            ledger,
            jobs: Arc::new(JobRegistry::new()),
            skills: Arc::new(skills),
            demo,
            providers: Arc::default(),
        })
    }

    pub fn default_provider(&self) -> String {
        if self.demo {
            return "demo".into();
        }
        self.config
            .default_target()
            .map(|t| t.provider)
            .or_else(|| self.config.providers.keys().next().cloned())
            .unwrap_or_default()
    }

    pub fn list_commands(&self) -> Vec<zest_core::commands::SlashCommand> {
        zest_core::commands::list_slash_commands(&self.skills, &self.mcp)
    }
}

struct BoardNotifier(tokio::sync::watch::Sender<()>);
impl zest_coordinator::DelegationNotifier for BoardNotifier {
    fn notify(&self, _: zest_coordinator::DelegationEvent) {
        self.0.send_replace(());
    }
}

#[derive(Clone, Default)]
pub struct Selection {
    pub provider: String,
    pub model: Option<String>,
    pub effort: Option<String>,
}

#[derive(Clone)]
pub struct Chat {
    #[cfg(windows)]
    pub computer: Arc<crate::computer::Controller>,
    browser: Arc<crate::web_content::Browser>,
    /// Acquire before the thread lock for any transcript write. Streaming
    /// checkpoints can then release the thread lock during disk I/O.
    transcript_writer: Arc<Mutex<()>>,
    inbox: InputInbox,
    pub project: Project,
    pub thread: Arc<Mutex<Thread>>,
    pub options: Arc<Mutex<Selection>>,
    pub policy: Arc<Mutex<ApprovalPolicy>>,
    pub context_meter: Arc<Mutex<Option<crate::context_meter::ContextUsageView>>>,
}

fn error(message: impl ToString) -> HarnessError {
    HarnessError::Other(message.to_string())
}

pub fn provider_failure(err: HarnessError) -> HarnessError {
    match err {
        HarnessError::Cancelled => err,
        other => error(other.turn_message()),
    }
}

impl Chat {
    /// This chat's browser, which the Workbench's Browser panel shows.
    pub fn browser(&self) -> Arc<crate::web_content::Browser> {
        self.browser.clone()
    }

    pub fn new(project: Project, thread: Thread) -> Self {
        let provider = thread
            .provider_id
            .clone()
            .unwrap_or_else(|| project.default_provider());
        let target = project
            .config
            .default_target()
            .filter(|t| t.provider == provider);
        let session_state = ProjectSessionState::load(&project.path, &provider);
        let prefs = session_state.get(&provider);
        // Real projects default to Auto (edits and verification checks run
        // unattended); a saved choice wins. The offline demo stays Manual so
        // its approval cards remain exercisable.
        let initial_mode = if project.demo {
            ApprovalMode::Manual
        } else {
            session_state.approval_mode.unwrap_or(ApprovalMode::Auto)
        };
        let options = Selection {
            provider,
            model: prefs
                .model
                .or_else(|| target.as_ref().and_then(|t| t.model.clone())),
            effort: prefs.effort.or_else(|| target.and_then(|t| t.effort)),
        };
        let chat = Self {
            project,
            thread: Arc::new(Mutex::new(thread)),
            #[cfg(windows)]
            computer: Arc::default(),
            browser: Arc::default(),
            transcript_writer: Arc::default(),
            inbox: InputInbox::default(),
            options: Arc::new(Mutex::new(options)),
            policy: Arc::new(Mutex::new(ApprovalPolicy::new(initial_mode))),
            context_meter: Arc::new(Mutex::new(None)),
        };
        chat.warm_up();
        chat
    }

    /// Gets the chat's provider ready for its next message in the background, so the message
    /// does not wait: for Codex, the app-server starts and opens the chat's thread with the
    /// settings that message will use. Called when the chat opens or its model is picked.
    pub fn warm_up(&self) {
        if self.project.demo {
            return;
        }
        let chat = self.clone();
        executor().spawn(async move {
            // The notices building the agent may raise are shown when a message is sent.
            let (events, _) = mpsc::unbounded();
            if let Ok((agent, _, _)) = chat.turn_agent(&events).await {
                let _ = agent.warm_up().await;
            }
        });
    }

    /// Formatted `provider · model · effort` line using the provider's real
    /// default model when no explicit override is chosen, so the composer chip
    /// displays the actual model name before the first turn runs.
    pub fn session_label(&self) -> String {
        let options = self.options.lock().unwrap().clone();
        let model = options.model.clone().unwrap_or_else(|| {
            if self.project.demo {
                "demo".to_string()
            } else if let Some(entry) = self.project.config.providers.get(&options.provider) {
                zest_core::descriptor_from_config(&options.provider, entry).default_model
            } else {
                zest_core::provider::descriptor_for_picker_id(&options.provider).default_model
            }
        });
        match options.effort.as_deref().filter(|e| !e.is_empty()) {
            Some(effort) => format!("{}  ·  {}  ·  {}", options.provider, model, effort),
            None => format!("{}  ·  {}", options.provider, model),
        }
    }

    pub fn current_context_usage(&self) -> Option<crate::context_meter::ContextUsageView> {
        if let Ok(guard) = self.context_meter.lock()
            && let Some(meter) = guard.as_ref()
        {
            return Some(meter.clone());
        }
        let (tx, _) = futures::channel::mpsc::unbounded();
        let (agent, _, _) = self.agent(&tx).ok()?;
        let checkpoints = self.thread.lock().ok().map_or(0, |t| t.checkpoints.len());
        let meter = crate::context_meter::estimate_context(&agent, checkpoints);
        if let Ok(mut guard) = self.context_meter.lock() {
            *guard = Some(meter.clone());
        }
        Some(meter)
    }

    // Commit the projection only after the atomic file replacement succeeds.
    pub fn edit<T>(&self, change: impl FnOnce(&mut Thread) -> Result<T>) -> Result<T> {
        let _writer = self.transcript_writer.lock().map_err(error)?;
        let mut live = self.thread.lock().map_err(error)?;
        let mut next = live.clone();
        let value = change(&mut next)?;
        self.project.store.save(&next)?;
        *live = next;
        Ok(value)
    }

    fn save_stream_checkpoint(&self) -> Result<()> {
        let _writer = self.transcript_writer.lock().map_err(error)?;
        let snapshot = self.thread.lock().map_err(error)?.clone();
        self.project.store.save(&snapshot)
    }

    /// Restores the conversation to a checkpoint in place: later messages and checkpoints are
    /// discarded and the provider session is dropped. Files the agent changed are not touched.
    /// Returns the checkpoint's label.
    pub fn rewind(&self, checkpoint_id: &str) -> Result<String> {
        let _writer = self.transcript_writer.lock().map_err(error)?;
        let mut live = self.thread.lock().map_err(error)?;
        let label = live
            .checkpoints
            .iter()
            .find(|checkpoint| checkpoint.id == checkpoint_id)
            .map(|checkpoint| checkpoint.label.clone())
            .ok_or_else(|| HarnessError::Other("That checkpoint is not part of this chat.".into()))?;
        *live = self.project.store.rewind_to_checkpoint(&live, checkpoint_id)?;
        Ok(label)
    }

    /// Takes a sent user message back so it can be edited: the conversation returns to just
    /// before it (the message and everything after it are discarded, like a rewind), and the
    /// message's text is returned for the composer. Files the agent changed are not touched.
    pub fn edit_message(&self, message_id: &str) -> Result<String> {
        let _writer = self.transcript_writer.lock().map_err(error)?;
        let mut live = self.thread.lock().map_err(error)?;
        let text = live
            .messages
            .iter()
            .find_map(|message| match message {
                StoredMessage::User { id, text, .. } if id == message_id => Some(text.clone()),
                _ => None,
            })
            .ok_or_else(|| HarnessError::Other("Only your own messages can be edited.".into()))?;
        *live = self.project.store.rewind_before_user_message(&live, message_id)?;
        Ok(text)
    }

    pub fn enqueue(&self, text: &str, files: Vec<ThreadInputAttachment>) -> Result<ThreadInput> {
        self.edit(|t| {
            t.enqueue_input(ThreadInputTarget::Followup, text, files)
                .map_err(error)
        })
    }

    /// Persist a step-scoped steering instruction and push it into the active
    /// turn's live [`InputInbox`] so the agent claims it before its next round.
    pub fn steer(&self, text: &str, files: Vec<ThreadInputAttachment>) -> Result<ThreadInput> {
        let input = self.edit(|t| {
            t.enqueue_input(ThreadInputTarget::Steer, text, files)
                .map_err(error)
        })?;
        self.inbox.enqueue(input.clone());
        Ok(input)
    }

    /// Promote an already-queued followup into a live mid-turn steer.
    pub fn promote_to_steer(&self, input_id: &str) -> Result<Option<ThreadInput>> {
        let promoted = self.edit(|t| {
            let Some(item) = t.pending_inputs.iter_mut().find(|p| p.id == input_id) else {
                return Ok(None);
            };
            item.target = ThreadInputTarget::Steer;
            Ok(Some(item.clone()))
        })?;
        if let Some(input) = promoted.as_ref() {
            self.inbox.enqueue(input.clone());
        }
        Ok(promoted)
    }

    pub fn update_queued_input(&self, input_id: &str, text: &str) -> Result<bool> {
        let updated = self.edit(|t| t.update_input(input_id, text).map_err(error))?;
        if updated {
            self.inbox.update_text(input_id, text);
        }
        Ok(updated)
    }

    pub fn remove_queued_input(&self, input_id: &str) -> Result<bool> {
        let removed = self.edit(|t| Ok(t.remove_input(input_id)))?;
        if removed {
            self.inbox.remove(input_id);
        }
        Ok(removed)
    }

    pub fn bridge(&self) -> Bridge {
        let (tx, mut commands) = tokio::sync::mpsc::unbounded_channel();
        let (events, rx) = mpsc::unbounded();
        let chat = self.clone();
        executor().spawn(async move {
            let mut cancel = CancelToken::new();
            let mut running: Option<tokio::task::JoinHandle<()>> = None;
            while let Some(command) = commands.recv().await {
                match command {
                    Cmd::Run(_) | Cmd::ComputerRun(_) | Cmd::Compact => {
                        // The UI releases its reservation only on End, the worker's final send.
                        if let Some(previous) = running.take() {
                            let _ = previous.await;
                        }
                        cancel = CancelToken::new();
                        let (chat, events, token) = (chat.clone(), events.clone(), cancel.clone());
                        running = Some(tokio::spawn(async move {
                            let result = match command {
                                Cmd::Run(id) => chat.run(&id, &events, &token).await,
                                Cmd::ComputerRun(prompt) => {
                                    #[cfg(windows)]
                                    {
                                        chat.run_computer(&prompt, &events, &token).await
                                    }
                                    #[cfg(not(windows))]
                                    {
                                        let _ = prompt;
                                        Err(error("Computer use is only available on Windows."))
                                    }
                                }
                                Cmd::Compact => chat.compact(&events, &token).await,
                                _ => unreachable!(),
                            };
                            let failed = result.is_err();
                            if let Err(e) = result {
                                emit(&events, EvKind::Failure(e.to_string()));
                            }
                            emit(
                                &events,
                                EvKind::End {
                                    tokens: 0,
                                    cancelled: failed || token.is_cancelled(),
                                },
                            );
                        }));
                    }
                    Cmd::Cancel => cancel.cancel(),
                    _ => {}
                }
            }
            cancel.cancel();
        });
        Bridge { tx, rx: Some(rx) }
    }

    pub fn agent(&self, events: &UnboundedSender<Ev>) -> Result<(Agent, String, &'static str)> {
        let options = self.options.lock().map_err(error)?.clone();
        #[cfg(windows)]
        let computer = self.computer.current(&self.session_label());
        let host = Arc::new(Interactions {
            #[cfg(windows)]
            live_computer: computer.as_ref().and_then(|(_, grant)| grant.clone()),
            #[cfg(not(windows))]
            live_computer: None,
            computer_denied: Default::default(),
            events: events.clone(),
            policy: self.policy.clone(),
        });
        let thread_id = self.thread.lock().map_err(error)?.id.clone();
        let (agent, kind) = if self.project.demo {
            let mut tools = ToolRegistry::new();
            register_write_tools(&mut tools, &self.project.path).map_err(error)?;
            register_question_tool(&mut tools);
            tools.register(Arc::new(zest_core::tools::browser::BrowserTool::new(self.browser.clone())));
            (
                Agent::new(Arc::new(Demo), tools)
                    .with_approver(host.clone())
                    .with_questioner(host.clone())
                    .with_policy(self.policy.clone()),
                "demo",
            )
        } else {
            let cfg = self
                .project
                .config
                .providers
                .get(&options.provider)
                .ok_or_else(|| {
                    error(format!(
                        "Choose a configured provider. '{}' is unavailable.",
                        options.provider
                    ))
                })?;
            let builder = RuntimeBuilder::new(&self.project.path)
                .with_config(self.project.config.clone())
                .with_provider(&options.provider)
                .with_approver(host.clone())
                .with_questioner(host.clone())
                .with_ledger(self.project.ledger.clone())
                .with_job_registry(self.project.jobs.clone())
                .with_browser_adapter(self.browser.clone())
                .with_html_artifacts(true)
                .with_policy(self.policy.clone())
                .with_job_owner(&thread_id)
                .with_parent_thread_id(&thread_id)
                .with_provider_pool(self.project.providers.clone());
            #[cfg(windows)]
            let builder = match computer {
                Some((session, _)) => builder.with_computer(session),
                None => builder,
            };
            // Remembered, not explicit: the choice is usually restored from
            // disk, and the picker only offers what the catalogue lists. A
            // model Codex or Claude stopped listing moves to its successor (or
            // the default) instead of refusing every turn in the chat.
            let session = builder
                .with_remembered_options(options.model.clone(), options.effort.clone())
                .build()?;
            for warning in session.warnings {
                emit(events, EvKind::Notice(warning));
            }
            if options.model.as_deref() != Some(session.model.as_str())
                && options.model.is_some()
            {
                // Keep the chip, the next turn and the saved choice on the model
                // that actually ran, so the move is announced once, not per chat.
                let mut current = self.options.lock().map_err(error)?;
                current.model = Some(session.model.clone());
                current.effort = Some(session.effort.clone()).filter(|e| !e.is_empty());
                let mut prefs = ProjectSessionState::load(&self.project.path, &options.provider);
                let saved = prefs.providers.entry(options.provider.clone()).or_default();
                saved.model = current.model.clone();
                saved.effort = current.effort.clone();
                if let Err(e) = prefs.save(&self.project.path) {
                    emit(events, EvKind::Notice(format!("Could not save the model choice: {e}")));
                }
            }
            (session.agent, cfg.kind_tag())
        };
        let t = self.thread.lock().map_err(error)?;
        t.assert_provider(&options.provider).map_err(error)?;
        t.assert_provider_kind(kind).map_err(error)?;
        Ok((
            agent
                .with_messages(t.agent_messages.clone())
                .with_provider_session(t.provider_session.clone())
                .with_provider_interaction(host),
            options.provider,
            kind,
        ))
    }

    /// [`Self::agent`] as a message runs it: with the enabled local integrations described.
    async fn turn_agent(&self, events: &UnboundedSender<Ev>) -> Result<(Agent, String, &'static str)> {
        let (mut agent, provider, kind) = self.agent(events)?;
        if !self.project.demo && let Ok(Some(context)) = tokio::task::spawn_blocking(crate::plugins::agent_context).await {
            let system = agent.system.get_or_insert_with(|| SystemPrompt::new(DEFAULT_SYSTEM));
            if !system.volatile.is_empty() { system.volatile.push_str("\n\n"); }
            system.volatile.push_str("# Enabled local integrations\n\n");
            system.volatile.push_str(&context);
        }
        Ok((agent, provider, kind))
    }

    async fn compact(&self, events: &UnboundedSender<Ev>, cancel: &CancelToken) -> Result<()> {
        let (mut agent, _, _) = self.agent(events)?;
        self.compact_agent(&mut agent, events, cancel).await
    }

    async fn compact_agent(
        &self,
        agent: &mut Agent,
        events: &UnboundedSender<Ev>,
        cancel: &CancelToken,
    ) -> Result<()> {
        let result = tokio::select! {
            res = agent.compact_context() => res.map_err(provider_failure)?,
            _ = cancel.cancelled() => return Err(HarnessError::Cancelled),
        };
        self.edit(|t| {
            self.project.store.create_checkpoint_with_metadata(
                t,
                "Before compaction",
                None,
                None,
                ThreadCheckpointKind::Compaction,
            )?;
            t.set_agent_messages(agent.messages_for_persist());
            t.provider_session = agent.provider_session();
            Ok(())
        })?;
        let message = match result {
            zest_core::agent::CompactionOutcome::Pruned { results_pruned, .. } => {
                format!("Compacted {results_pruned} tool results.")
            }
            zest_core::agent::CompactionOutcome::Summarized { .. } => {
                "Compacted conversation context.".into()
            }
        };
        emit(events, EvKind::Notice(message));
        Ok(())
    }

    #[cfg(windows)]
    async fn run_computer(
        &self,
        prompt: &str,
        events: &UnboundedSender<Ev>,
        cancel: &CancelToken,
    ) -> Result<()> {
        let label = self.session_label();
        let (session, grant) = self
            .computer
            .current(&label)
            .ok_or_else(|| error("Computer is not connected to this chat."))?;
        let options = self.options.lock().map_err(error)?.clone();
        if self.project.demo {
            return Err(error(
                "Offline demo provider cannot run the Freefall vision brain. Pick a configured API provider.",
            ));
        }
        let cfg = self
            .project
            .config
            .providers
            .get(&options.provider)
            .ok_or_else(|| {
                error(format!(
                    "Choose a configured provider. '{}' is unavailable.",
                    options.provider
                ))
            })?;
        let kind = cfg.kind_tag();
        let (registry, skipped) =
            ProviderRegistry::from_config_at(&self.project.config, &self.project.path);
        let provider = registry
            .get(&options.provider)
            .map(|p| self.project.providers.reuse(&options.provider, cfg, p))
            .ok_or_else(|| {
                if let Some(s) = skipped.iter().find(|s| s.id == options.provider) {
                    error(format!(
                        "Provider '{}' is unavailable: {}",
                        options.provider, s.reason
                    ))
                } else {
                    error(format!(
                        "Provider '{}' is not configured.",
                        options.provider
                    ))
                }
            })?;
        if provider.owns_agent_loop() {
            return Err(error(
                "CLI-owned providers cannot run Computer use. Switch to an API provider (e.g. DeepSeek, Anthropic, OpenAI).",
            ));
        }
        let models = provider.models();
        let chosen_model = options
            .model
            .clone()
            .unwrap_or_else(|| provider.default_model().to_string());
        let brain_model = zest_core::tools::computer::vision_model_for(&chosen_model, &models)
            .unwrap_or(chosen_model);

        let approver = Arc::new(Interactions {
            live_computer: grant,
            computer_denied: Default::default(),
            events: events.clone(),
            policy: self.policy.clone(),
        });

        let user_id = new_id("user");
        let assistant_id = new_id("assistant");
        let run_id = new_id("turn");
        self.edit(|t| {
            t.ensure_provider(&options.provider).map_err(error)?;
            t.ensure_provider_kind(kind).map_err(error)?;
            t.apply_user(&user_id, prompt);
            t.apply_assistant_start(&assistant_id, None);
            t.record_event(ThreadEventKind::TurnStarted {
                turn_id: run_id.clone(),
            });
            Ok(())
        })?;

        emit(events, EvKind::Start);
        emit(
            events,
            EvKind::SessionInfo(format!(
                "{}  ·  {}  ·  computer",
                options.provider, brain_model
            )),
        );

        let brain = zest_core::computer::Brain::new(
            session.backend.clone(),
            provider.clone(),
            &brain_model,
            self.project.ledger.clone(),
            approver,
            self.policy.clone(),
            zest_core::computer::BrainConfig {
                live: session.live,
                ..Default::default()
            },
        )
        .with_instant_memory(session.instant_memory.clone());

        let mut step_seq = 0usize;
        let mut emitted_reply = false;
        let result = brain
            .run(prompt, Some(cancel), |ev| match ev {
                zest_core::computer::BrainEvent::Progress(msg) => {
                    self.computer.progress(&msg);
                }
                zest_core::computer::BrainEvent::Command {
                    turn,
                    command,
                    via,
                    ok,
                    detail,
                } => {
                    step_seq += 1;
                    let act_id = format!("ff-{run_id}-{step_seq}");
                    let status = if ok { "done" } else { "failed" };
                    let title = if ok {
                        format!("T{turn} {command} ({via})")
                    } else {
                        format!("T{turn} {command} — {detail}")
                    };
                    if let Ok(mut t) = self.thread.lock() {
                        t.apply_provider_activity(&assistant_id, &act_id, &title, status, None);
                    }
                    emit(
                        events,
                        EvKind::Activity {
                            id: act_id,
                            title: title.clone(),
                            status: status.into(),
                        },
                    );
                    self.computer.progress(&command);
                }
                zest_core::computer::BrainEvent::Reply { text, first } => {
                    let chunk = if first || !emitted_reply {
                        emitted_reply = true;
                        text
                    } else {
                        format!("\n{text}")
                    };
                    if let Ok(mut t) = self.thread.lock() {
                        t.apply_text_delta(&assistant_id, &chunk);
                    }
                    emit(events, EvKind::Text(chunk));
                }
            })
            .await;

        let final_res = match result.status {
            zest_core::computer::RunStatus::Done | zest_core::computer::RunStatus::Asked => {
                if !emitted_reply && !result.summary.trim().is_empty() {
                    if let Ok(mut t) = self.thread.lock() {
                        t.apply_text_delta(&assistant_id, &result.summary);
                    }
                    emit(events, EvKind::Text(result.summary.clone()));
                }
                Ok(())
            }
            zest_core::computer::RunStatus::Stopped => {
                if cancel.is_cancelled() {
                    Err(HarnessError::Cancelled)
                } else {
                    let msg = result
                        .error
                        .unwrap_or_else(|| "Computer stopped (Esc×2 or safety stop).".into());
                    if !emitted_reply {
                        if let Ok(mut t) = self.thread.lock() {
                            t.apply_text_delta(&assistant_id, &msg);
                        }
                        emit(events, EvKind::Text(msg));
                    }
                    Ok(())
                }
            }
            zest_core::computer::RunStatus::Timeout
            | zest_core::computer::RunStatus::MaxTurns
            | zest_core::computer::RunStatus::Error => {
                Err(error(result.error.unwrap_or(result.summary)))
            }
        };

        let _ = self.edit(|t| {
            match &final_res {
                Ok(()) => t.apply_done(&assistant_id),
                Err(e) => {
                    t.terminalize_interrupted();
                    t.apply_error(&assistant_id, &e.to_string());
                }
            }
            t.record_event(ThreadEventKind::TurnCompleted {
                turn_id: run_id.clone(),
                status: if final_res.is_ok() { "done" } else { "error" }.into(),
            });
            Ok(())
        });

        final_res
    }

    async fn run(
        &self,
        input_id: &str,
        events: &UnboundedSender<Ev>,
        cancel: &CancelToken,
    ) -> Result<()> {
        let (mut agent, provider, kind) = self.turn_agent(events).await?;
        let assistant = new_id("assistant");
        let user = new_id("user");
        let run = new_id("turn");
        let lifecycle = ChatPersistence::open(&self.project.path)?;
        let (content, active_goal_criteria) = self.edit(|t| {
            t.ensure_provider(&provider).map_err(error)?;
            t.ensure_provider_kind(kind).map_err(error)?;
            let input = t
                .claim_input(input_id)
                .ok_or_else(|| error("Queued message no longer exists"))?;
            let files: Vec<_> = input.attachments.into_iter().map(to_attachment).collect();
            let raw_text = match parse_goal_command(&input.text) {
                Some(GoalCommand::Set(criteria)) => criteria,
                _ => input.text.as_str(),
            };
            let mut expanded = expand_command(raw_text, &self.project.skills, &self.project.mcp);
            if expanded.command.is_none()
                && self.policy.lock().map_err(error)?.mode() == ApprovalMode::Plan
            {
                expanded = expand_command_as(raw_text, &self.project.skills, "plan");
            }
            let active_criteria = t
                .active_goal
                .as_ref()
                .filter(|g| !g.paused)
                .map(|g| g.criteria.clone());
            if let Some(criteria) = &active_criteria {
                expanded.prompt = frame_goal_prompt(criteria, &expanded.prompt);
            }
            let blocks = attachments::build_user_content(&expanded.prompt, &files);
            if blocks.is_empty() {
                return Err(error("Message has no usable content"));
            }
            let display = attachments::format_display_message(&input.text, &files);
            self.project.store.create_checkpoint_with_metadata(
                t,
                "Before turn",
                Some(user.clone()),
                Some(truncate_chars(&display, 100)),
                ThreadCheckpointKind::Turn,
            )?;
            t.apply_user(&user, &display);
            t.apply_assistant_start(&assistant, expanded.command.as_deref());
            t.record_event(ThreadEventKind::TurnStarted {
                turn_id: run.clone(),
            });
            Ok((blocks, active_criteria))
        })?;
        agent = agent.with_goal(active_goal_criteria.clone());
        let recorded = match lifecycle.runs.create_or_resume_for_turn(
            &run,
            &self.thread.lock().map_err(error)?.id,
            &provider,
            &user,
            &assistant,
        ) {
            Ok(_) => true,
            Err(e) => {
                emit(
                    events,
                    EvKind::Notice(format!("Run history unavailable: {e}")),
                );
                false
            }
        };
        agent.set_next_run_id(run.clone());
        emit(events, EvKind::Start);
        emit(
            events,
            EvKind::SessionInfo(format!(
                "{}  ·  {}  ·  {}",
                provider, agent.model, agent.effort
            )),
        );
        let mut last_save = Instant::now();
        let mut checkpoint: Option<tokio::task::JoinHandle<()>> = None;
        let checkpoint_failed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut has_text = false;
        let mut round_break = false;
        let mut on_event = |event: StreamEvent<'_>| {
            if let StreamEvent::ToolCallResult {
                metadata: Some(ToolMetadata::Delegation { job_id: Some(id), .. }), ..
            } = &event {
                if let Err(e) = self.project.delegations.apply_dispatch_receipt(&self.project.path, id) {
                    emit(events, EvKind::Notice(e));
                }
            }
            if let StreamEvent::ResumeHandle(handle) = event {
                if recorded && let Err(e) = lifecycle.runs.set_resume_handle(&run, handle) {
                    emit(events, EvKind::Notice(e.to_string()));
                }
                return;
            }
            {
                let mut t = self.thread.lock().expect("thread");
                match &event {
                    StreamEvent::ToolCallStart { .. } if has_text => round_break = true,
                    StreamEvent::Text(s) if !s.trim().is_empty() => {
                        if round_break && !s.starts_with('\n') {
                            t.apply_text_delta(&assistant, "\n\n");
                            emit(events, EvKind::Text("\n\n".into()));
                        }
                        has_text = true;
                        round_break = false;
                    }
                    _ => {}
                }
                if let Some(ui) = apply(&mut t, &assistant, event) {
                    emit(events, ui);
                }
            }
            if last_save.elapsed() >= Duration::from_millis(250)
                && checkpoint.as_ref().is_none_or(|task| task.is_finished())
            {
                last_save = Instant::now();
                let chat = self.clone();
                let events = events.clone();
                let failed = checkpoint_failed.clone();
                checkpoint = Some(tokio::task::spawn_blocking(move || {
                    if let Err(e) = chat.save_stream_checkpoint()
                        && !failed.swap(true, std::sync::atomic::Ordering::Relaxed)
                    {
                        emit(&events, EvKind::Notice(e.to_string()));
                    }
                }));
            }
        };
        {
            let chat_for_claim = self.clone();
            let events_for_claim = events.clone();
            self.inbox.set_claim_observer(Arc::new(move |claimed| {
                for input in claimed {
                    if let Ok(mut t) = chat_for_claim.thread.lock() {
                        let _ = t.claim_input(&input.id);
                    }
                    emit(
                        &events_for_claim,
                        EvKind::SteerApplied {
                            id: input.id,
                            text: input.text,
                        },
                    );
                }
            }));
        }
        let result = agent
            .send_blocks_cancellable_with_inbox(content, &mut on_event, Some(cancel), Some(&self.inbox))
            .await
            .map_err(provider_failure);
        if let Some(task) = checkpoint
            && let Err(e) = task.await
        {
            emit(events, EvKind::Notice(format!("Transcript checkpoint failed: {e}")));
        }
        let mut goal_completed = false;
        let checkpoints = {
            let _writer = self.transcript_writer.lock().map_err(error)?;
            let mut t = self.thread.lock().map_err(error)?;
            match &result {
                Ok(()) => {
                    t.apply_done(&assistant);
                    t.set_agent_messages(agent.messages_for_persist());
                    t.provider_session = agent.provider_session();
                    if active_goal_criteria.is_some() {
                        let cli_met = t
                            .messages
                            .last()
                            .is_some_and(|m| m.searchable_text().contains(GOAL_MET_MARKER));
                        if agent.goal_satisfied() || cli_met {
                            t.active_goal = None;
                            goal_completed = true;
                        }
                    }
                }
                Err(e) => {
                    t.terminalize_interrupted();
                    t.apply_error(&assistant, &e.to_string());
                    // The agent committed the completed part of the turn, closed with an
                    // interruption note: tools may already have changed files, so the next turn
                    // must see it. The agent decides whether the provider session survives: a
                    // CLI provider keeps it after a Stop, which it recorded itself; anything
                    // else starts over.
                    t.set_agent_messages(agent.messages_for_persist());
                    t.provider_session = agent.provider_session();
                    if cancel.is_cancelled()
                        && let Some(goal) = t.active_goal.as_mut()
                    {
                        goal.paused = true;
                    }
                }
            }
            let status = if cancel.is_cancelled() {
                "cancelled"
            } else if result.is_ok() {
                "done"
            } else {
                "error"
            };
            t.record_event(ThreadEventKind::TurnCompleted {
                turn_id: run.clone(),
                status: status.into(),
            });
            if let Err(e) = self.project.store.save(&t) {
                let _ = lifecycle
                    .runs
                    .mark_failed(&run, "Final transcript could not be saved");
                return Err(e);
            }
            let marked = if !recorded {
                Ok(())
            } else {
                match &result {
                    Ok(()) => lifecycle
                        .runs
                        .mark_completed(&run, agent.last_usage.as_ref()),
                    Err(HarnessError::Cancelled) => lifecycle.runs.mark_aborted(&run),
                    Err(e) => lifecycle.runs.mark_failed(&run, e.to_string()),
                }
            };
            if let Err(e) = marked {
                emit(
                    events,
                    EvKind::Notice(format!("Could not finish run record: {e}")),
                );
            }
            t.checkpoints.len()
        };
        let mut meter = crate::context_meter::estimate_context(&agent, checkpoints);
        if goal_completed {
            emit(events, EvKind::Notice("Goal completed.".into()));
        }
        if result.is_ok() && meter.should_auto_compact && !cancel.is_cancelled() {
            emit(events, EvKind::Notice("Compacting context…".into()));
            match self.compact_agent(&mut agent, events, cancel).await {
                Ok(()) => meter = crate::context_meter::estimate_context(&agent, checkpoints + 1),
                Err(e) => emit(events, EvKind::Notice(format!("Compaction: {e}"))),
            }
        }
        if let Ok(mut guard) = self.context_meter.lock() {
            *guard = Some(meter.clone());
        }
        let source = if meter.source == "estimate" {
            "estimated"
        } else {
            "measured"
        };
        emit(
            events,
            EvKind::SessionInfo(format!(
                "{}  ·  {}  ·  {:.0}% context  ·  {} tokens left ({source})",
                provider, agent.model, meter.percent_full, meter.remaining_tokens
            )),
        );
        result
    }
}

fn emit(events: &UnboundedSender<Ev>, kind: EvKind) {
    let _ = events.unbounded_send(Ev {
        at: Instant::now(),
        kind,
    });
}

fn apply(t: &mut Thread, msg: &str, ev: StreamEvent<'_>) -> Option<EvKind> {
    Some(match ev {
        StreamEvent::Text(s) => {
            t.apply_text_delta(msg, s);
            EvKind::Text(s.into())
        }
        StreamEvent::Thinking(s) => {
            t.apply_thinking_delta(msg, s);
            EvKind::Thinking(s.into())
        }
        StreamEvent::ToolCallStart { name, id } => {
            t.apply_tool_start(msg, id, name);
            EvKind::ToolStart {
                id: id.into(),
                name: name.into(),
            }
        }
        StreamEvent::ToolCallResult {
            name,
            id,
            summary,
            is_error,
            path,
            diff,
            metadata,
        } => {
            let artifact = crate::artifact::metadata_document(metadata.as_ref());
            t.apply_tool_result(msg, id, name, summary, is_error, path, diff, metadata);
            EvKind::ToolResult {
                artifact,
                id: id.into(),
                summary: summary.into(),
                diff: diff.map(str::to_owned),
                is_error,
            }
        }
        StreamEvent::ProviderActivity { id, title, status } => {
            t.apply_provider_activity(msg, id, title, status, None);
            EvKind::Activity {
                id: id.into(),
                title: title.into(),
                status: status.into(),
            }
        }
        StreamEvent::ApprovalNeeded {
            approval_id,
            tool_call_id,
            tool_name,
            path,
            summary,
            diff,
            ..
        } => {
            t.apply_approval_needed(
                msg,
                &tool_call_id,
                &tool_name,
                &approval_id,
                &path,
                &summary,
                &diff,
            );
            return None;
        }
        StreamEvent::ModelSubstituted { requested, served } => {
            EvKind::Notice(format!("Requested {requested}, provider served {served}"))
        }
        _ => return None,
    })
}

pub fn to_attachment(f: ThreadInputAttachment) -> AttachmentInput {
    AttachmentInput {
        name: f.name,
        detail: f.detail,
        content: f.content,
        status: f.status,
        kind: f.kind,
        media_type: f.media_type,
        data_base64: f.data_base64,
    }
}

pub fn prepared(f: attachments::PreparedAttachment) -> ThreadInputAttachment {
    ThreadInputAttachment {
        name: f.name,
        detail: f.detail,
        content: f.content,
        status: f.status,
        kind: Some(f.kind),
        media_type: f.media_type,
        data_base64: f.data_base64,
    }
}

/// Offline mode exercises the same Agent, history, event, attachment and persistence path.
struct Demo;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_offline_demo_announces_its_tool_call_like_a_streaming_provider() {
        let request = TurnRequest {
            model: "offline".into(),
            system: None,
            messages: vec![zest_core::Message::user_text("Demo: write")],
            tools: Vec::new(),
            allow_tool_use: true,
            max_tokens: 1024,
            effort: None,
            thinking: false,
            provider_session: None,
            interaction: None,
            cancel: None,
        };
        let mut started = Vec::new();
        let mut sink = |event: StreamEvent<'_>| {
            if let StreamEvent::ToolCallStart { name, id } = event {
                started.push((name.to_string(), id.to_string()));
            }
        };
        let done = futures::executor::block_on(Demo.stream_turn(&request, &mut sink)).unwrap();
        let call = &done.content[0];
        assert_eq!(
            started,
            [(call["name"].as_str().unwrap().to_string(), call["id"].as_str().unwrap().to_string())]
        );
    }

    #[test]
    fn delayed_stream_checkpoint_keeps_a_followup_queued_during_the_turn() {
        let dir = tempfile::tempdir().unwrap();
        let project = Project::open(dir.path().into(), true).unwrap();
        let chat = Chat::new(project, Thread::new());
        let id = chat.thread.lock().unwrap().id.clone();
        let (resume, delayed) = std::sync::mpsc::channel();
        let writer = chat.clone();
        let checkpoint = std::thread::spawn(move || {
            delayed.recv().unwrap();
            writer.save_stream_checkpoint()
        });
        let input = chat.enqueue("Keep this queued", vec![]).unwrap();
        resume.send(()).unwrap();
        checkpoint.join().unwrap().unwrap();
        assert_eq!(chat.project.store.load(&id).unwrap().pending_inputs[0].id, input.id);
    }

    #[test]
    fn unavailable_provider_leaves_the_input_queued_for_retry() {
        let dir = tempfile::tempdir().unwrap();
        let mut project = Project::open(dir.path().into(), true).unwrap();
        project.demo = false;
        let chat = Chat::new(project, Thread::new());
        chat.options.lock().unwrap().provider = "missing-provider".into();
        let input = chat.enqueue("Keep my message", vec![]).unwrap();
        let (events, _rx) = mpsc::unbounded();
        let result = executor().block_on(chat.run(&input.id, &events, &CancelToken::new()));
        assert!(result.unwrap_err().to_string().contains("Choose a configured provider"));
        let id = chat.thread.lock().unwrap().id.clone();
        let saved = chat.project.store.load(&id).unwrap();
        assert_eq!(saved.pending_inputs[0].id, input.id);
        assert!(saved.messages.is_empty());
        assert!(saved.agent_messages.is_empty());
    }

    /// Cursor support was removed. A config whose default still names it and a
    /// chat saved on it both open: new chats use a remaining provider, and the
    /// old chat keeps its history and asks for a configured provider.
    #[test]
    fn a_default_and_a_chat_on_the_removed_cursor_provider_still_open() {
        let dir = tempfile::tempdir().unwrap();
        let mut project = Project::open(dir.path().into(), true).unwrap();
        project.demo = false;
        project.config = Config::parse(
            "[providers.cursor]\nkind = \"cursor_acp\"\nmode = \"plan\"\n\n\
             [providers.claude]\nkind = \"claude_code\"\n\n\
             [default]\nprovider = \"cursor\"\nmodel = \"composer-2.5\"\n",
        )
        .unwrap();
        assert_eq!(project.default_provider(), "claude");

        let id = "thread-cursor-chat";
        std::fs::write(
            project.store.dir().join(format!("{id}.json")),
            r#"{"version":5,"id":"thread-cursor-chat","createdAt":1,"updatedAt":2,
"providerId":"cursor","providerKind":"cursor_acp",
"providerSession":{"kind":"cursor_acp","session_id":"cursor-session-1"},
"messages":[{"role":"user","id":"u1","text":"earlier question"}],"agentMessages":[]}"#,
        )
        .unwrap();
        let thread = project.store.load(id).unwrap();
        assert_eq!(thread.provider_session, None);
        let chat = Chat::new(project, thread);
        assert_eq!(chat.options.lock().unwrap().provider, "cursor");
        let input = chat.enqueue("new question", vec![]).unwrap();
        let (events, _rx) = mpsc::unbounded();
        let result = executor().block_on(chat.run(&input.id, &events, &CancelToken::new()));
        assert!(result.unwrap_err().to_string().contains("'cursor' is unavailable"));
        let saved = chat.project.store.load(id).unwrap();
        assert_eq!(saved.messages[0].searchable_text(), "earlier question");
        assert_eq!(saved.pending_inputs[0].id, input.id, "the new message waits for a provider");
    }

    /// A chat whose remembered model the provider stopped listing still runs:
    /// it moves to a model the provider offers instead of refusing every turn.
    #[test]
    fn a_model_the_provider_no_longer_lists_moves_instead_of_refusing() {
        const KEY: &str = "ZEST_NATIVE_TEST_STALE_MODEL_KEY";
        // SAFETY: a variable only this test reads.
        unsafe { std::env::set_var(KEY, "test-key") };
        let dir = tempfile::tempdir().unwrap();
        let mut project = Project::open(dir.path().into(), true).unwrap();
        project.demo = false;
        project.config.providers.insert(
            "anthropic".into(),
            zest_core::config::ProviderConfig::Anthropic {
                api_key_env: KEY.into(),
                model: None,
                credential: None,
            },
        );
        let chat = Chat::new(project, Thread::new());
        *chat.options.lock().unwrap() = Selection {
            provider: "anthropic".into(),
            model: Some("claude-retired-1".into()),
            effort: None,
        };
        let (events, mut rx) = mpsc::unbounded::<Ev>();
        assert!(chat.agent(&events).is_ok(), "the stale model refused the turn");
        let model = chat.options.lock().unwrap().model.clone().unwrap();
        assert_ne!(model, "claude-retired-1");
        let saved = ProjectSessionState::load(&chat.project.path, "anthropic");
        assert_eq!(saved.get("anthropic").model.as_deref(), Some(model.as_str()), "the move was not saved");
        let mut notices = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            if let EvKind::Notice(text) = ev.kind {
                notices.push(text);
            }
        }
        assert!(
            notices.iter().any(|n| n.contains("claude-retired-1")),
            "the move was not announced: {notices:?}"
        );
    }

    #[test]
    fn rewind_restores_a_checkpoint_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let project = Project::open(dir.path().into(), true).unwrap();
        let chat = Chat::new(project, Thread::new());
        let (events, _rx) = mpsc::unbounded();
        for text in ["First question", "Second question"] {
            let input = chat.enqueue(text, vec![]).unwrap();
            executor()
                .block_on(chat.run(&input.id, &events, &CancelToken::new()))
                .unwrap();
        }
        let (before_second, kept) = {
            let t = chat.thread.lock().unwrap();
            assert_eq!(t.checkpoints.len(), 2, "one checkpoint before each turn");
            (t.checkpoints[1].id.clone(), t.checkpoints[1].message_count)
        };

        assert_eq!(chat.rewind(&before_second).unwrap(), "Before turn");

        let id = chat.thread.lock().unwrap().id.clone();
        let saved = chat.project.store.load(&id).unwrap();
        assert_eq!(saved.messages.len(), kept, "the second turn is gone");
        assert_eq!(saved.messages[0].searchable_text(), "First question");
        assert_eq!(saved.checkpoints.len(), 2, "checkpoints up to the restored one stay");
        assert_eq!(saved.provider_session, None);
        assert_eq!(chat.thread.lock().unwrap().messages.len(), kept, "the open chat matches");
        assert!(chat.rewind("not-a-checkpoint").is_err());
    }

    #[test]
    fn editing_a_message_returns_to_just_before_it() {
        let dir = tempfile::tempdir().unwrap();
        let project = Project::open(dir.path().into(), true).unwrap();
        let chat = Chat::new(project, Thread::new());
        let (events, _rx) = mpsc::unbounded();
        for text in ["First question", "Second question"] {
            let input = chat.enqueue(text, vec![]).unwrap();
            executor()
                .block_on(chat.run(&input.id, &events, &CancelToken::new()))
                .unwrap();
        }
        let user_ids: Vec<String> = chat
            .thread
            .lock()
            .unwrap()
            .messages
            .iter()
            .filter_map(|m| match m {
                StoredMessage::User { id, .. } => Some(id.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(user_ids.len(), 2);

        assert_eq!(chat.edit_message(&user_ids[1]).unwrap(), "Second question");
        let id = chat.thread.lock().unwrap().id.clone();
        let saved = chat.project.store.load(&id).unwrap();
        assert_eq!(saved.messages.len(), 2, "only the first turn is left");
        assert_eq!(saved.messages[0].searchable_text(), "First question");
        assert_eq!(saved.provider_session, None);

        assert_eq!(chat.edit_message(&user_ids[0]).unwrap(), "First question");
        assert!(chat.thread.lock().unwrap().messages.is_empty(), "editing the first message empties the chat");
        assert!(chat.edit_message("not-a-message").is_err());
    }

    #[test]
    fn a_stopped_turn_keeps_its_interrupted_history() {
        let dir = tempfile::tempdir().unwrap();
        let project = Project::open(dir.path().into(), true).unwrap();
        let chat = Chat::new(project, Thread::new());
        chat.thread.lock().unwrap().provider_session =
            Some(zest_core::provider::ProviderSessionRef::CodexAppServer { thread_id: "stale".into() });
        let input = chat.enqueue("Explain the stop button", vec![]).unwrap();
        let (events, mut rx) = mpsc::unbounded::<Ev>();
        let cancel = CancelToken::new();
        let stopper = cancel.clone();
        // Stop at the first streamed word, while the demo provider waits 35 ms before the next.
        // A thread that slept a fixed 150 ms first sometimes woke after the whole reply.
        let stop = async move {
            use futures::StreamExt;
            while let Some(event) = rx.next().await {
                if matches!(event.kind, EvKind::Text(_)) {
                    stopper.cancel();
                    break;
                }
            }
            futures::future::pending::<()>().await
        };
        let result = executor().block_on(async {
            let run = std::pin::pin!(chat.run(&input.id, &events, &cancel));
            match futures::future::select(run, std::pin::pin!(stop)).await {
                futures::future::Either::Left((result, _)) => result,
                futures::future::Either::Right(((), _)) => unreachable!("the stop never ends"),
            }
        });
        assert!(matches!(result, Err(HarnessError::Cancelled)), "{result:?}");

        let id = chat.thread.lock().unwrap().id.clone();
        let saved = chat.project.store.load(&id).unwrap();
        let wire = serde_json::to_string(&saved.agent_messages).unwrap();
        assert!(wire.contains("Explain the stop button"), "the user message is kept: {wire}");
        assert!(wire.contains("this turn was interrupted"), "the interruption note is kept: {wire}");
        assert_eq!(saved.provider_session, None, "an API provider's session does not survive a Stop");
    }

    #[test]
    fn provider_transport_details_stay_out_of_chat_errors() {
        let err = HarnessError::Stream {
            kind: "internal".into(),
            message: "private transport diagnostic".into(),
        };
        assert!(!provider_failure(err).to_string().contains("private transport diagnostic"));
        assert!(matches!(provider_failure(HarnessError::Cancelled), HarnessError::Cancelled));
    }

    #[test]
    fn real_projects_default_to_auto_and_honor_saved_approval_mode_while_demo_stays_manual() {
        let demo_dir = tempfile::tempdir().unwrap();
        let demo_project = Project::open(demo_dir.path().into(), true).unwrap();
        let demo_chat = Chat::new(demo_project, Thread::new());
        assert_eq!(demo_chat.policy.lock().unwrap().mode(), ApprovalMode::Manual);

        let real_dir = tempfile::tempdir().unwrap();
        let registry_dir = tempfile::tempdir().unwrap();
        let real_project = Project::open_with_registry(real_dir.path().into(), false, registry_dir.path().into()).unwrap();
        let default_chat = Chat::new(real_project.clone(), Thread::new());
        assert_eq!(default_chat.policy.lock().unwrap().mode(), ApprovalMode::Auto);

        let mut state = ProjectSessionState::load(&real_project.path, "");
        state.set_approval_mode(ApprovalMode::AcceptEdits);
        state.save(&real_project.path).unwrap();
        let saved_chat = Chat::new(real_project, Thread::new());
        assert_eq!(saved_chat.policy.lock().unwrap().mode(), ApprovalMode::AcceptEdits);
    }

    #[test]
    fn steer_and_promote_to_steer_persist_and_feed_the_live_inbox() {
        let dir = tempfile::tempdir().unwrap();
        let project = Project::open(dir.path().into(), true).unwrap();
        let chat = Chat::new(project, Thread::new());

        let steer = chat.steer("Focus on tests first", vec![]).unwrap();
        assert_eq!(steer.target, ThreadInputTarget::Steer);
        let claimed = chat.inbox.claim_next_step();
        assert_eq!(claimed.len(), 1);
        assert_eq!(claimed[0].id, steer.id);

        let followup = chat.enqueue("Also update docs", vec![]).unwrap();
        assert_eq!(followup.target, ThreadInputTarget::Followup);
        assert!(chat.inbox.claim_next_step().is_empty());

        let promoted = chat
            .promote_to_steer(&followup.id)
            .unwrap()
            .expect("queued followup should promote");
        assert_eq!(promoted.target, ThreadInputTarget::Steer);
        assert_eq!(chat.inbox.claim_next_step().len(), 1);
    }
}
#[async_trait::async_trait]
impl Provider for Demo {
    fn id(&self) -> &str {
        "demo"
    }
    fn default_model(&self) -> &str {
        "offline"
    }
    fn auth_status(&self) -> auth::AuthStatus {
        auth::AuthStatus::Ready { account: None }
    }
    async fn stream_turn(
        &self,
        req: &TurnRequest,
        f: &mut (dyn for<'a> FnMut(StreamEvent<'a>) + Send),
    ) -> Result<Completion> {
        let prompt = req
            .messages
            .last()
            .and_then(|m| m.content.first())
            .and_then(|b| b.get("text"))
            .and_then(|s| s.as_str());
        let tool = match prompt {
            Some("Demo: write") => Some((
                "write_file",
                serde_json::json!({"path":"demo.txt","content":"Approved in GPUI"}),
            )),
            // Opens a real page in the chat's browser, so the Browser panel has
            // something to show. Needs the network, unlike the other triggers.
            Some("Demo: browse") => Some((
                "browser",
                serde_json::json!({"action": "open", "url": "https://example.com"}),
            )),
            Some("Demo: question") => Some((
                "ask_user",
                serde_json::json!({"question":"Which file?","choices":["First","Second"]}),
            )),
            _ => None,
        };
        if let Some((name, input)) = tool.filter(|_| req.allow_tool_use) {
            let id = new_id("demo-tool");
            // Streaming providers announce a call before it runs; the window
            // opens its row on this and drops a result it never saw start.
            f(StreamEvent::ToolCallStart { name, id: &id });
            return Ok(Completion {
                content: vec![
                    serde_json::json!({"type":"tool_use","id":id,"name":name,"input":input}),
                ],
                stop_reason: Some("tool_use".into()),
                usage: Default::default(),
                usage_available: false,
                limits: None,
                served_model: None,
                provider_session: None,
            });
        }
        // Links to click: a plain click opens the Zest Browser, Ctrl+click your own.
        let answer = if prompt == Some("Demo: link") {
            "Two pages to try: [example.com](https://example.com) and \
             [the IANA page](https://www.iana.org/help/example-domains)."
                .to_owned()
        } else {
            format!("Offline reply. This conversation has {} wire messages.", req.messages.len())
        };
        f(StreamEvent::Thinking("Checking conversation history."));
        for word in answer.split_inclusive(' ') {
            f(StreamEvent::Text(word));
            tokio::time::sleep(Duration::from_millis(35)).await;
        }
        Ok(Completion {
            content: vec![serde_json::json!({"type":"text", "text":answer})],
            stop_reason: Some("end_turn".into()),
            usage: Default::default(),
            usage_available: false,
            limits: None,
            served_model: None,
            provider_session: None,
        })
    }
}
