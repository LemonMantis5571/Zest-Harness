use super::*;
use crate::native::{Chat, Project};
use crate::native_view::button;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use zest_core::{ApprovalMode, Thread, ThreadSummary};
mod board;
mod panes;
use panes::{Direction, Layout};
mod chrome;
mod profile;
mod recent;
mod extras;
mod updates;
mod wallpaper;
mod projects;
mod toasts;
mod palette;
mod model_picker;
mod mcp;
mod providers;
mod launcher;
mod background;
mod no_focus;
mod advisor;
mod activity;
mod review;
mod dock;
mod browser_bar;
use toasts::ToastKind;
#[path = "workspace_test.rs"]
mod workspace_test;

actions!(
    native_workspace,
    [
        NewChat,
        FindChat,
        OpenFolder,
        ToggleSplit,
        ZoomPane,
        MinimizePane,
        ClosePanel,
        ToggleWorkbench
    ]
);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Panel {
    Chat,
    Profile,
    Appearance,
    #[cfg(windows)]
    Computer,
    ChatView,
    Search,
    Settings,
    Providers,
    Advisor,
    Commands,
    Mcp,
    Activity,
    Browser,
    Outline,
    Files,
    Changes,
    Usage,
    Jobs,
    Delegation,
    Worktrees,
    PullRequests,
    Extras,
    Checkpoints,
    Rename,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ChatAttention {
    Approval,
    Question,
    Failed,
    Ready,
}

impl ChatAttention {
    fn title(self) -> &'static str {
        match self {
            Self::Approval => "Approval needed",
            Self::Question => "Input needed",
            Self::Failed => "Request failed",
            Self::Ready => "Response ready",
        }
    }
    fn pending(self, root: &Root) -> bool {
        match self {
            Self::Approval => root
                .cards
                .iter()
                .any(|c| matches!(c.request, interaction::Request::Approval { .. })),
            Self::Question => root
                .cards
                .iter()
                .any(|c| matches!(c.request, interaction::Request::Question { .. })),
            _ => true,
        }
    }
}
#[derive(Debug, PartialEq, Eq)]
enum AlertRoute {
    Quiet,
    Banner,
    System,
}

fn chat_alert_route(focused: bool, visible: bool) -> AlertRoute {
    match (focused, visible) {
        (false, _) => AlertRoute::System,
        (true, true) => AlertRoute::Quiet,
        (true, false) => AlertRoute::Banner,
    }
}

impl EventEmitter<ChatAttention> for Root {}

enum ComposerPopover {
    Model(Option<Point<Pixels>>),
    Mode(Point<Pixels>),
    Context(Point<Pixels>),
    ChatMenu(Point<Pixels>),
}

impl ComposerPopover {
    fn tag(&self) -> &'static str {
        match self {
            Self::Model(_) => "model",
            Self::Mode(_) => "mode",
            Self::Context(_) => "context",
            Self::ChatMenu(_) => "chat_menu",
        }
    }
}

struct ChangesState {
    snapshot: Option<zest_core::WorkspaceChangeSet>,
    selected_file: Option<String>,
    commit_input: Entity<Composer>,
    /// Pull request title, description and the branch to create, filled by
    /// **Draft with AI** and read by **Commit, push & open PR**.
    pr_title_input: Entity<Composer>,
    pr_body_input: Entity<Composer>,
    branch_input: Entity<Composer>,
    busy_action: Option<&'static str>,
    action_notice: Option<(bool, String)>,
    review: review::Review,
    /// Focus for the review, so its single-letter keys only act while it has the focus.
    review_focus: FocusHandle,
}

pub struct Workspace {
    project: Project,
    board: board::Board,
    projects: projects::ProjectPanels,
    extras: extras::Extras,
    update: updates::UpdateState,
    update_watch: Option<Task<()>>,
    wallpaper: wallpaper::Background,
    chats: HashMap<String, Entity<Root>>,
    draft_ids: Vec<String>,
    active: String,
    layout: Option<Layout>,
    saved_layouts: Vec<Layout>,
    alerts: Vec<(String, ChatAttention, String)>,
    history: Arc<Vec<ThreadSummary>>,
    // Edits that landed after the background directory scan started.
    loading_history: Option<HashMap<String, ThreadSummary>>,
    panel: Panel,
    popover: Option<ComposerPopover>,
    /// Tracks a just-dismissed popover so clicking its trigger button closes it
    /// cleanly instead of MouseDown dismissing the backdrop and MouseUp re-opening it.
    popover_dismissed: Option<(std::time::Instant, &'static str)>,
    filter: Entity<Composer>,
    hits: Vec<search::Hit>,
    search_term: String,
    search_task: Option<Task<()>>,
    search_cancel: zest_core::CancelToken,
    focus: FocusHandle,
    toasts: toasts::Toasts,
    /// The checkpoint whose Rewind is waiting for confirmation.
    rewind_confirm: Option<String>,
    /// The chat whose Delete is waiting for confirmation.
    delete_confirm: Option<String>,
    /// The chat whose sidebar-row Delete is waiting for confirmation in the "Delete chat?" dialog.
    row_delete: Option<String>,
    /// Chats whose turn finished or failed while they were not on screen, until opened.
    unread: std::collections::HashSet<String>,
    /// Delegation card statuses at the last check, for alerting on changes; `None` before the first.
    delegation_seen: Option<HashMap<String, zest_coordinator::DelegationStatus>>,
    palette: Option<palette::Palette>,
    model_picker: model_picker::Picker,
    mcp_page: mcp::McpPage,
    providers_page: providers::ProvidersPage,
    advisor_draft: advisor::AdvisorDraft,
    /// The last Workbench > Activity workspace check result.
    workspace_check: Option<String>,
    /// Auto-detected and `.zest/actions.toml` check/run actions for this project.
    project_actions: Vec<zest_core::jobs::ProjectAction>,
    /// The project action Workbench > Activity is asking to remove.
    remove_action_confirm: Option<String>,
    /// Selected job id in `Workbench > Jobs` for live output inspection.
    selected_job: Option<String>,
    changes: ChangesState,
    report: String,
    report_epoch: usize,
    login: Option<zest_core::auth::LoginProcess>,
    directory: String,
    entries: Vec<workspace_files::WorkspaceFileView>,
    preview: Option<workspace_files::WorkspaceFileContent>,
    preview_line: Option<usize>,
    /// The Browser panel's address field.
    address: browser_bar::AddressBar,
    /// Places visited, for the sidebar's back and forward arrows.
    nav: Vec<(Panel, String)>,
    nav_index: usize,
    sidebar_open: bool,
    /// The Workbench tool shown beside the chat, if any ([`dock`]).
    dock: Option<Panel>,
    /// The tool the Workbench button opens next.
    dock_last: Panel,
    dock_width: f32,
    profile: profile::ProfileState,
    /// Chats started outside a project, for the sidebar's Recent section.
    free_chats: Vec<ThreadSummary>,
    /// Other known projects and their recent chats, shown in the sidebar Projects tree.
    other_projects: Vec<(PathBuf, String, Vec<ThreadSummary>)>,
    /// Focus targets for the page tabs, so arrow keys can move focus with the selection.
    tab_focus: Vec<FocusHandle>,
    project_open: bool,
    /// The checkout's branch when the window opened, for chats without a recorded one.
    branch: Option<String>,
}

const PAGES: &[(Panel, &str)] = &[
    (Panel::Profile, "Your profile"),
    (Panel::Appearance, "Appearance"),
    #[cfg(windows)]
    (Panel::Computer, "Computer use"),
    (Panel::ChatView, "Chat view"),
    (Panel::Search, "Find chats"),
    (Panel::Providers, "Providers"),
    (Panel::Settings, "Model & permissions"),
    (Panel::Advisor, "Advisor"),
    (Panel::Commands, "Skills & MCP"),
    (Panel::Mcp, "MCP servers"),
    (Panel::Activity, "Activity"),
    (Panel::Outline, "Outline"),
    (Panel::Files, "Files"),
    (Panel::Changes, "Changes"),
    (Panel::Worktrees, "Worktrees"),
    (Panel::PullRequests, "Pull requests"),
    (Panel::Extras, "Add-ons"),
    (Panel::Usage, "Usage"),
    (Panel::Jobs, "Jobs"),
    (Panel::Delegation, "Delegation"),
    (Panel::Checkpoints, "Checkpoints"),
];

impl Workspace {
    fn new(project: Project, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let filter = cx.new(Composer::new);
        cx.observe(&filter, |this, _, cx| {
            this.search(cx);
            cx.notify();
        })
        .detach();
        cx.subscribe_in(
            &filter,
            window,
            |this, _, ev: &ComposerEvent, window, cx| {
                if let ComposerEvent::Send { text, .. } = ev {
                    match this.panel {
                        Panel::Profile => this.save_profile_name(text, cx),
                        Panel::Rename => {
                            let result = this.chat(cx).edit(|t| {
                                t.set_title(text).map_err(zest_core::HarnessError::Other)
                            });
                            match result {
                                Ok(_) => this.panel = Panel::Chat,
                                Err(e) => this.toast(ToastKind::Error, e.to_string(), cx),
                            }
                            this.refresh(cx);
                        }
                        Panel::Search => {
                            let term = text.to_lowercase();
                            if let Some(row) = this
                                .history
                                .iter()
                                .find(|r| chat_title(r).to_lowercase().contains(&term))
                            {
                                this.open(&row.id.clone(), window, cx);
                            } else if let Some(hit) = this
                                .hits
                                .first()
                                .cloned()
                                .filter(|_| this.search_term == *text)
                            {
                                this.open_hit(&hit, window, cx);
                            } else if let Some(&(page, _)) = PAGES.iter().find(|(p, name)| {
                                *p != Panel::Search && name.to_lowercase().contains(&term)
                            }) {
                                this.page(page, window, cx);
                            } else {
                                this.filter.update(cx, |field, cx| {
                                    field.text = text.clone();
                                    field.sel = text.len()..text.len();
                                    cx.notify();
                                });
                            }
                        }
                        _ => {}
                    }
                }
            },
        )
        .detach();
        let commit_input = cx.new(Composer::new);
        commit_input.update(cx, |field, _| field.placeholder = "Commit message…");
        cx.subscribe(&commit_input, |ws, _, ev: &ComposerEvent, cx| {
            if let ComposerEvent::Send { text, .. } | ComposerEvent::Steer { text, .. } = ev {
                ws.run_git_commit(text.clone(), cx);
            }
        })
        .detach();
        let pr_title_input = cx.new(Composer::new);
        pr_title_input.update(cx, |field, _| field.placeholder = "Pull request title…");
        let pr_body_input = cx.new(Composer::new);
        pr_body_input.update(cx, |field, _| {
            field.placeholder = "Pull request description…";
            field.multiline_field = true;
        });
        let branch_input = cx.new(Composer::new);
        branch_input.update(cx, |field, _| field.placeholder = "New branch (blank keeps the current one)…");
        let board = board::Board::new(&project, cx);
        let branch = zest_core::worktree_chat::chat_git_baseline(&project.path).and_then(|(_, b)| b);
        let project_actions = zest_core::jobs::discover_project_actions(&project.path);
        let model_picker = model_picker::Picker::new(window, cx);
        let address = browser_bar::AddressBar::new(window, cx);
        let mut ws = Self {
            board,
            projects: projects::ProjectPanels::default(),
            extras: extras::Extras::default(),
            update: updates::UpdateState::default(),
            update_watch: None,
            wallpaper: wallpaper::Background::default(),
            project,
            chats: HashMap::new(),
            draft_ids: vec![],
            active: String::new(),
            layout: None,
            saved_layouts: Vec::new(),
            alerts: Vec::new(),
            history: Arc::default(),
            loading_history: None,
            panel: Panel::Chat,
            popover: None,
            popover_dismissed: None,
            filter,
            focus: cx.focus_handle(),
            toasts: toasts::Toasts::default(),
            rewind_confirm: None,
            delete_confirm: None,
            row_delete: None,
            unread: Default::default(),
            delegation_seen: None,
            palette: None,
            model_picker,
            mcp_page: mcp::McpPage::default(),
            providers_page: providers::ProvidersPage::default(),
            advisor_draft: advisor::AdvisorDraft::default(),
            workspace_check: None,
            project_actions,
            remove_action_confirm: None,
            selected_job: None,
            changes: ChangesState {
                snapshot: None,
                selected_file: None,
                commit_input,
                pr_title_input,
                pr_body_input,
                branch_input,
                busy_action: None,
                action_notice: None,
                review: review::Review::default(),
                review_focus: cx.focus_handle(),
            },
            report: String::new(),
            report_epoch: 0,
            login: None,
            directory: String::new(),
            entries: vec![],
            preview: None,
            preview_line: None,
            address,
            hits: vec![],
            search_term: String::new(),
            search_task: None,
            search_cancel: zest_core::CancelToken::new(),
            nav: Vec::new(),
            nav_index: 0,
            sidebar_open: true,
            profile: profile::ProfileState::default(),
            free_chats: Vec::new(),
            other_projects: Vec::new(),
            tab_focus: (0..12).map(|_| cx.focus_handle()).collect(),
            dock: None,
            dock_last: Panel::Changes,
            dock_width: dock::DEFAULT_DOCK,
            project_open: true,
            branch,
        };
        ws.new_chat(window, cx);
        ws.load_history(cx);
        ws.load_free_chats(cx);
        ws.load_other_projects(cx);
        ws.watch_jobs(cx);
        ws.check_delegations(cx);
        // Nothing can answer a chat yet: open on the page that fixes that.
        if !ws.project.demo && ws.project.config.providers.is_empty() {
            ws.panel = Panel::Providers;
            ws.load_providers(cx);
        }
        (ws.profile.name, ws.profile.avatar) = profile::load_user();
        ws.load_extras(cx);
        ws.watch_updates(cx);
        ws.watch_pages(cx);
        ws.load_wallpaper(cx);
        ws
    }

    fn chat(&self, cx: &App) -> Chat {
        self.chats[&self.active]
            .read(cx)
            .native
            .as_ref()
            .unwrap()
            .clone()
    }

    fn load_history(&mut self, cx: &mut Context<Self>) {
        if self.loading_history.is_some() {
            return;
        }
        self.loading_history = Some(HashMap::new());
        let store = self.project.store.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { store.list() })
                .await;
            let _ = this.update(cx, |ws, cx| {
                let updates = ws.loading_history.take().unwrap_or_default();
                match result {
                    Ok(rows) => {
                        ws.history = Arc::new(merge_history(rows, updates));
                        ws.draft_ids
                            .retain(|id| !ws.history.iter().any(|row| row.id == *id));
                        ws.refresh_search(cx);
                    }
                    Err(e) => ws.toast(ToastKind::Error, e.to_string(), cx),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        let chat = self.chat(cx);
        self.update_history(chat.thread.lock().unwrap().summary(), cx);
    }

    fn update_history(&mut self, summary: ThreadSummary, cx: &mut Context<Self>) {
        if summary.message_count == 0
            && summary.pending_input_count == 0
            && !self.history.iter().any(|row| row.id == summary.id)
        {
            return;
        }
        if let Some(updates) = &mut self.loading_history {
            updates.insert(summary.id.clone(), summary.clone());
        }
        self.draft_ids.retain(|id| id != &summary.id);
        let rows = Arc::make_mut(&mut self.history);
        rows.retain(|row| row.id != summary.id);
        let index = rows.partition_point(|row| history_order(row, &summary).is_lt());
        rows.insert(index, summary);
        self.refresh_search(cx);
        cx.notify();
    }

    fn refresh_search(&mut self, cx: &mut Context<Self>) {
        if self.panel == Panel::Search {
            self.search_term.clear();
            self.hits.clear();
            self.search(cx);
        }
    }

    fn search(&mut self, cx: &mut Context<Self>) {
        if self.panel != Panel::Search {
            return;
        }
        let term = self.filter.read(cx).text.trim().to_string();
        if term == self.search_term {
            return;
        }
        self.search_term = term.clone();
        self.hits.clear();
        self.search_task = None;
        self.search_cancel.cancel();
        if term.is_empty() {
            return;
        }
        self.search_cancel = zest_core::CancelToken::new();
        let cancel = self.search_cancel.clone();
        let store = self.project.store.clone();
        self.search_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(180))
                .await;
            let query = term.clone();
            let hits = cx
                .background_executor()
                .spawn(async move { search::search(&store, &query, &cancel) })
                .await;
            let _ = this.update(cx, |ws, cx| {
                if ws.search_term == term && ws.panel == Panel::Search {
                    match hits {
                        Ok(hits) => ws.hits = hits,
                        Err(e) => ws.toast(ToastKind::Error, e.to_string(), cx),
                    }
                    cx.notify();
                }
            });
        }));
    }

    fn open_hit(&mut self, hit: &search::Hit, window: &mut Window, cx: &mut Context<Self>) {
        self.open(&hit.thread, window, cx);
        if self.active != hit.thread {
            return;
        }
        self.chats[&self.active].update(cx, |r, cx| {
            if r.reveal_message(&hit.message) {
                cx.notify();
            }
        });
    }

    fn new_chat(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut thread = Thread::new();
        if let Some((commit, branch)) =
            zest_core::worktree_chat::chat_git_baseline(&self.project.path)
        {
            thread.ensure_git_context(branch, Some(commit));
        }
        self.add(thread, window, cx);
    }

    fn add(&mut self, thread: Thread, window: &mut Window, cx: &mut Context<Self>) {
        let id = thread.id.clone();
        if thread.messages.is_empty()
            && thread.pending_inputs.is_empty()
            && !self.history.iter().any(|row| row.id == id)
            && !self.draft_ids.contains(&id)
        {
            self.draft_ids.push(id.clone());
        }
        let native = Chat::new(self.project.clone(), thread);
        let view = cx.new(|cx| Root::open_chat(native, window, cx));
        cx.subscribe(&view, |this, view, _: &ChatChanged, cx| {
            let summary = view
                .read(cx)
                .native
                .as_ref()
                .unwrap()
                .thread
                .lock()
                .unwrap()
                .summary();
            this.alerts
                .retain(|(id, kind, _)| *id != summary.id || kind.pending(view.read(cx)));
            this.update_history(summary, cx);
        })
        .detach();
        let chat_id = id.clone();
        cx.subscribe_in(
            &view,
            window,
            move |ws, chat, event: &ChatAttention, w, cx| {
                if !event.pending(chat.read(cx)) {
                    return;
                }
                let visible = ws.panel == Panel::Chat
                    && (ws.active == chat_id
                        || ws
                            .layout
                            .as_ref()
                            .is_some_and(|l| l.ids().contains(&chat_id) && l.visible(&chat_id)));
                let route = chat_alert_route(w.is_window_active(), visible);
                if route == AlertRoute::Quiet {
                    return;
                }
                if matches!(event, ChatAttention::Ready | ChatAttention::Failed) {
                    ws.unread.insert(chat_id.clone());
                }
                let native = chat.read(cx).native.as_ref().unwrap();
                let title = native
                    .thread
                    .lock()
                    .unwrap()
                    .title
                    .clone()
                    .unwrap_or_else(|| "New chat".into());
                let label = format!("{} · {title}", event.title());
                if route == AlertRoute::System {
                    cx.show_system_notification(SystemNotification {
                        tag: format!("{}/{}", cx.entity_id().as_u64(), chat_id).into(),
                        title: event.title().into(),
                        body: title.into(),
                        actions: Vec::new(),
                    });
                } else if !ws
                    .alerts
                    .iter()
                    .any(|(id, kind, _)| *id == chat_id && kind == event)
                {
                    ws.alerts.push((chat_id.clone(), *event, label));
                    cx.notify();
                }
            },
        )
        .detach();
        let owner = id.clone();
        cx.subscribe_in(&view, window, move |ws, _, event: &native_view::ChooseModel, w, cx| {
            ws.select_chat(&owner);
            ws.toggle_popover(ComposerPopover::Model(event.0), cx);
            if matches!(ws.popover, Some(ComposerPopover::Model(_))) {
                ws.open_model_picker(w, cx);
            }
        })
        .detach();
        let owner = id.clone();
        cx.subscribe(&view, move |ws, _, _: &native_view::ShowBrowser, cx| {
            if ws.active == owner && browser_pane::EMBEDS && !ws.shows(Panel::Browser) {
                ws.reveal_tool(Panel::Browser);
                cx.notify();
            }
        })
        .detach();
        let owner = id.clone();
        cx.subscribe(&view, move |ws, _, event: &native_view::OpenLink, cx| {
            ws.select_chat(&owner);
            ws.popover = None;
            ws.open_in_browser(event.0.clone(), cx);
        })
        .detach();
        let owner = id.clone();
        cx.subscribe(&view, move |ws, _, event: &native_view::ChooseMode, cx| {
            ws.select_chat(&owner);
            ws.toggle_popover(ComposerPopover::Mode(event.0), cx);
        })
        .detach();
        let owner = id.clone();
        cx.subscribe(&view, move |ws, _, event: &native_view::ShowContext, cx| {
            ws.select_chat(&owner);
            ws.toggle_popover(ComposerPopover::Context(event.0), cx);
        })
        .detach();
        let owner = id.clone();
        cx.subscribe_in(&view, window, move |ws, _, _: &native_view::ComposerOpenFolder, w, cx| {
            ws.select_chat(&owner);
            ws.popover = None;
            ws.pick_project(w, cx);
        })
        .detach();
        let owner = id.clone();
        cx.subscribe_in(&view, window, move |ws, _, _: &native_view::ComposerOpenChanges, w, cx| {
            ws.select_chat(&owner);
            ws.popover = None;
            ws.open_dock(Panel::Changes, w, cx);
        })
        .detach();
        let owner = id.clone();
        cx.subscribe_in(&view, window, move |ws, _, _: &native_view::ComposerOpenPr, w, cx| {
            ws.select_chat(&owner);
            ws.popover = None;
            ws.page(Panel::PullRequests, w, cx);
        })
        .detach();
        let owner = id.clone();
        cx.subscribe_in(&view, window, move |ws, _, _: &native_view::ForkFromChat, w, cx| {
            ws.select_chat(&owner);
            ws.popover = None;
            ws.fork(None, w, cx);
        })
        .detach();
        let owner = id.clone();
        cx.subscribe_in(
            &view,
            window,
            move |ws, _, event: &native_view::OpenLocalFile, _, cx| {
                ws.select_chat(&owner);
                ws.popover = None;
                ws.reveal_tool(Panel::Files);
                ws.preview_line = event.line;
                ws.browse(event.rel_path.clone(), false, cx);
                cx.notify();
            },
        )
        .detach();
        window.focus(&view.read(cx).composer.read(cx).focus.clone(), cx);
        let focused = id.clone();
        cx.on_focus_in(
            &view.read(cx).composer.read(cx).focus.clone(),
            window,
            move |ws, _, cx| {
                if ws.active != focused
                    && ws.layout.as_ref().is_some_and(|layout| {
                        layout.ids().contains(&focused) && layout.visible(&focused)
                    })
                {
                    ws.active = focused.clone();
                    cx.notify();
                }
            },
        )
        .detach();
        self.chats.insert(id.clone(), view);
        self.select_chat(&id);
        self.panel = Panel::Chat;
        cx.notify();
    }

    fn open(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        if id != self.active
            && let Some(prev) = self.chats.get(&self.active).cloned()
            && prev.read(cx).side.open
        {
            prev.update(cx, |r, cx| r.close_side(cx));
        }
        if let Some(chat) = self.chats.get(id).cloned() {
            self.select_chat(id);
            self.panel = Panel::Chat;
            window.focus(&chat.read(cx).composer.read(cx).focus.clone(), cx);
        } else {
            match self.project.store.load_with_recovery(id) {
                Ok(loaded) => {
                    self.toast(ToastKind::Warning, loaded.warning.unwrap_or_default(), cx);
                    self.add(loaded.thread, window, cx);
                }
                Err(e) => self.toast(ToastKind::Error, e.to_string(), cx),
            }
        }
        cx.notify();
    }

    fn select_chat(&mut self, id: &str) {
        if let Some(layout) = &mut self.layout {
            layout.open(&self.active, id);
        }
        self.alerts.retain(|(owner, _, _)| owner != id);
        self.unread.remove(id);
        self.active = id.into();
    }

    fn split(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(group) = self.layout.take() {
            self.saved_layouts.push(group);
        } else {
            self.add_pane(Direction::Across, window, cx);
        }
        self.panel = Panel::Chat;
        cx.notify();
    }

    /// Deletes a chat after the user confirmed it: its file, checkpoints, spilled tool output
    /// and search entries go (`ThreadStore::delete`), it leaves the sidebar, alerts and split
    /// layout, and the newest remaining chat (or a new one) opens. Refused while its turn runs.
    fn delete_chat(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.delete_confirm = None;
        self.row_delete = None;
        if self.turn_running(id, cx) {
            self.toast(ToastKind::Info, DELETE_WHILE_RUNNING, cx);
            return;
        }
        let title = self.history.iter().find(|row| row.id == id).map(chat_title);
        if let Err(e) = self.project.store.delete(id) {
            self.toast(ToastKind::Error, e.to_string(), cx);
            return;
        }
        if self.layout.as_ref().is_some_and(|layout| layout.ids().iter().any(|pane| pane == id)) {
            self.close_pane(id, window, cx);
        }
        self.chats.remove(id);
        self.draft_ids.retain(|draft| draft != id);
        self.alerts.retain(|(owner, _, _)| owner != id);
        self.unread.remove(id);
        let mut history = (*self.history).clone();
        history.retain(|row| row.id != id);
        self.history = Arc::new(history);
        if self.active == id || !self.chats.contains_key(&self.active) {
            match self.history.first().map(|row| row.id.clone()) {
                Some(next) => self.open(&next, window, cx),
                None => self.new_chat(window, cx),
            }
            if !self.chats.contains_key(&self.active) {
                self.new_chat(window, cx);
            }
        }
        let name = title.unwrap_or_else(|| "the chat".into());
        self.toast(ToastKind::Success, format!("Deleted {name}."), cx);
        cx.notify();
    }

    fn turn_running(&self, id: &str, cx: &App) -> bool {
        self.chats.get(id).is_some_and(|chat| chat.read(cx).turn_active)
    }

    /// A chat row's Delete: opens the "Delete chat?" dialog, or refuses at once while that
    /// chat's turn runs. Confirming calls `delete_chat`, as the header's Delete does.
    fn ask_delete_chat(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.turn_running(id, cx) {
            self.toast(ToastKind::Info, DELETE_WHILE_RUNNING, cx);
            return;
        }
        self.row_delete = Some(id.to_string());
        // Off the row's button, so Enter cannot reopen the dialog and Escape closes it.
        window.focus(&self.focus, cx);
        cx.notify();
    }

    /// Pins or unpins a saved chat from its sidebar row or the header menu. An open chat
    /// changes through its live thread, so a later save keeps the pin; any other chat
    /// changes in its file. The row moves at once (pinned chats come first).
    fn set_chat_pinned(&mut self, id: &str, pinned: bool, cx: &mut Context<Self>) {
        let live = self.chats.get(id).and_then(|chat| chat.read(cx).native.clone());
        let result = match live {
            Some(chat) => chat
                .edit(|thread| {
                    thread.set_pinned(pinned);
                    Ok(thread.summary())
                })
                .map_err(|e| e.to_string()),
            None => self.project.store.set_pinned(id, pinned).map_err(|e| e.to_string()),
        };
        match result {
            Ok(summary) => self.update_history(summary, cx),
            Err(e) => self.toast(ToastKind::Error, e, cx),
        }
    }

    /// Restores the active chat to a checkpoint in place, after the user confirmed it.
    fn rewind(&mut self, checkpoint: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.rewind_confirm = None;
        let root = self.chats[&self.active].clone();
        if root.read(cx).turn_active {
            self.toast(ToastKind::Info, "Stop the running turn before rewinding.", cx);
            return;
        }
        match self.chat(cx).rewind(checkpoint) {
            Ok(label) => {
                root.update(cx, |r, cx| {
                    r.native_start = None;
                    r.restore_native();
                    cx.notify();
                });
                self.refresh(cx);
                self.toast(ToastKind::Success, format!("Rewound to {label}."), cx);
                self.page(Panel::Chat, window, cx);
            }
            Err(e) => self.toast(ToastKind::Error, e.to_string(), cx),
        }
        cx.notify();
    }

    /// One checkpoint in Workbench > Checkpoints: its label and preview, Fork, and Rewind,
    /// which asks first because it discards everything after the checkpoint.
    fn checkpoint_row(
        &self,
        cp: &zest_core::ThreadCheckpoint,
        busy: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = cp.id.clone();
        let label = match cp.preview.as_deref().filter(|p| !p.is_empty()) {
            Some(preview) => format!("{}  ·  {preview}", cp.label),
            None => cp.label.clone(),
        };
        let confirming = self.rewind_confirm.as_deref() == Some(cp.id.as_str());
        let mut row = div()
            .flex()
            .items_center()
            .gap_2()
            .px_3()
            .py_2()
            .rounded(px(8.))
            .border_1()
            .border_color(rgb(crate::theme::border()))
            .bg(rgb(crate::theme::card()))
            .child(div().flex_1().min_w_0().truncate().child(label.clone()));
        if confirming {
            let yes = id.clone();
            row = row
                .child(crate::ui::button(
                    SharedString::from(format!("rewind-yes-{id}")),
                    crate::ui::Variant::Destructive,
                    None,
                    "Discard later messages",
                    cx.listener(move |ws, _, w, cx| ws.rewind(&yes, w, cx)),
                ))
                .child(crate::ui::button(
                    SharedString::from(format!("rewind-no-{id}")),
                    crate::ui::Variant::Ghost,
                    None,
                    "Cancel",
                    cx.listener(|ws, _, _, cx| {
                        ws.rewind_confirm = None;
                        cx.notify();
                    }),
                ));
        } else {
            let fork = id.clone();
            row = row.child(crate::ui::button(
                SharedString::from(format!("fork-{id}")),
                crate::ui::Variant::Outline,
                Some(crate::theme::Icon::Split),
                "Fork",
                cx.listener(move |ws, _, w, cx| ws.fork(Some(&fork), w, cx)),
            ));
            if !busy {
                let ask = id.clone();
                row = row.child(crate::ui::button(
                    SharedString::from(format!("rewind-{id}")),
                    crate::ui::Variant::Outline,
                    Some(crate::theme::Icon::RotateCcw),
                    "Rewind",
                    cx.listener(move |ws, _, _, cx| {
                        ws.rewind_confirm = Some(ask.clone());
                        cx.notify();
                    }),
                ));
            }
        }
        let mut block = div().flex().flex_col().gap_1().child(row);
        if confirming {
            block = block.child(crate::ui::hint(
                "Rewinding deletes the messages after this checkpoint from the chat. Files the agent changed stay as they are.",
            ));
        }
        block.into_any_element()
    }

    fn fork(&mut self, checkpoint: Option<&str>, window: &mut Window, cx: &mut Context<Self>) {
        let chat = self.chat(cx);
        if self.chats[&self.active].read(cx).turn_active {
            return;
        }
        let thread = chat.thread.lock().unwrap();
        let fork = match checkpoint {
            Some(id) => self.project.store.fork_from_checkpoint(&thread, id, None),
            None => self.project.store.fork(&thread, None),
        };
        match fork {
            Ok(child) => {
                self.add(child, window, cx);
                self.refresh(cx);
            }
            Err(e) => self.toast(ToastKind::Error, e.to_string(), cx),
        }
        cx.notify();
    }

    fn page(&mut self, panel: Panel, window: &mut Window, cx: &mut Context<Self>) {
        let from = self.panel;
        self.panel = panel;
        self.report_epoch += 1;
        self.projects.refresh_task = None;
        self.report.clear();
        self.load_panel(panel, window, cx);
        // Back from another page: the tool beside the chat may be out of date.
        if panel == Panel::Chat
            && from != Panel::Chat
            && let Some(tool) = self.dock
        {
            self.load_panel(tool, window, cx);
        }
        cx.notify();
    }

    /// Fetches what `panel` shows, whether it is the page or beside the chat.
    fn load_panel(&mut self, panel: Panel, window: &mut Window, cx: &mut Context<Self>) {
        match panel {
            Panel::Rename | Panel::Search => {
                if panel == Panel::Search {
                    self.load_history(cx);
                }
                let initial = if panel == Panel::Rename {
                    self.chat(cx)
                        .thread
                        .lock()
                        .unwrap()
                        .title
                        .clone()
                        .unwrap_or_default()
                } else {
                    String::new()
                };
                self.filter.update(cx, |field, cx| {
                    field.placeholder = if panel == Panel::Rename {
                        "Chat title"
                    } else {
                        "Search chats and commands"
                    };
                    field.text = initial;
                    field.sel = 0..field.text.len();
                    field.marked = None;
                    field.reversed = false;
                    cx.notify();
                });
                window.focus(&self.filter.read(cx).focus.clone(), cx);
            }
            Panel::Files => {
                self.preview_line = None;
                self.browse(self.directory.clone(), true, cx);
            }
            Panel::Changes => self.load_changes(cx),
            Panel::Worktrees => self.load_worktrees(cx),
            Panel::PullRequests => {
                self.filter.update(cx, |field, cx| {
                    field.placeholder = "Search title, project, branch, or number";
                    field.text.clear();
                    field.sel = 0..0;
                    field.marked = None;
                    field.reversed = false;
                    cx.notify();
                });
                self.load_pull_requests(cx);
            }
            Panel::Extras => self.load_extras(cx),
            Panel::Mcp => self.load_mcp(cx),
            Panel::Providers => self.load_providers(cx),
            // Models offers Sign in only for a provider that is not signed in.
            Panel::Settings => self.check_sign_ins(),
            Panel::Advisor => self.load_advisor(cx),
            Panel::Delegation => self.load_board(true, cx),
            Panel::Activity => {
                self.project_actions = zest_core::jobs::discover_project_actions(&self.project.path);
            }
            Panel::Jobs => {
                self.project_actions = zest_core::jobs::discover_project_actions(&self.project.path);
                let thread = &self.active;
                let jobs = self.project.jobs.list(Some(thread));
                let keep_selected = self
                    .selected_job
                    .as_ref()
                    .is_some_and(|sel| jobs.iter().any(|j| &j.id == sel));
                if !keep_selected {
                    self.selected_job = jobs.first().map(|j| j.id.clone());
                }
                let lines: Vec<_> = jobs
                    .iter()
                    .map(|j| format!("{}  ·  {:?}  ·  {}", j.kind, j.status, j.label))
                    .collect();
                self.report = if lines.is_empty() {
                    "No background jobs for this chat.".into()
                } else {
                    lines.join("\n")
                };
            }
            Panel::Usage => {
                let snap = self.project.ledger.lock().unwrap().snapshot();
                self.report = snap
                    .providers
                    .iter()
                    .map(|p| {
                        format!(
                            "{}\n{} requests  ·  {} input tokens  ·  {} output tokens",
                            p.provider_id,
                            p.measured.requests,
                            p.measured.input_tokens,
                            p.measured.output_tokens
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n\n");
                if self.report.is_empty() {
                    self.report = "No measured usage yet.".into();
                }
            }
            Panel::Profile => self.load_profile(cx),
            Panel::Chat => window.focus(
                &self.chats[&self.active]
                    .read(cx)
                    .composer
                    .read(cx)
                    .focus
                    .clone(),
                cx,
            ),
            _ => {}
        }
    }

    fn select_model(
        &mut self,
        provider: &str,
        model: Option<String>,
        effort: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let chat = self.chat(cx);
        if self.chats[&self.active].read(cx).turn_active {
            return;
        }
        let owner = chat.thread.lock().unwrap().provider_id.clone();
        let before = self.active.clone();
        if owner.as_deref().is_some_and(|id| id != provider) && !self.switch_provider(provider, window, cx) {
            // The conversation continues in a copy on the new provider, which is now the
            // active chat and gets the choice; or the switch failed.
            if self.active != before {
                self.select_model(provider, model, effort, window, cx);
            }
            cx.notify();
            return;
        }
        {
            let mut prefs = zest_core::ProjectSessionState::load(&self.project.path, provider);
            let saved = prefs.providers.entry(provider.to_owned()).or_default();
            saved.model = model.clone();
            saved.effort = effort.clone();
            if let Err(e) = prefs.save(&self.project.path) {
                self.toast(ToastKind::Error, e.to_string(), cx);
            }
            *chat.options.lock().unwrap() = native::Selection {
                provider: provider.into(),
                model,
                effort,
            };
            chat.warm_up();
            self.chats[&self.active].update(cx, |r, cx| {
                r.session_label = chat.session_label();
                cx.notify();
            });
        }
        cx.notify();
    }

    /// Sets the active chat's permission mode. `persist_default` also saves it
    /// as the project's default for chats opened later.
    fn set_approval_mode(&mut self, mode: ApprovalMode, persist_default: bool, cx: &mut Context<Self>) {
        let chat = self.chat(cx);
        chat.policy.lock().unwrap().set_mode(mode);
        if persist_default && !self.project.demo {
            let provider = chat.options.lock().unwrap().provider.clone();
            let mut prefs = zest_core::ProjectSessionState::load(&self.project.path, &provider);
            prefs.set_approval_mode(mode);
            if let Err(e) = prefs.save(&self.project.path) {
                self.toast(ToastKind::Error, e.to_string(), cx);
            }
        }
        cx.notify();
    }

    /// Moves the active chat to another provider. When both use Zest's own agent loop, or the
    /// chat has no messages yet, the chat keeps its id and history (returns `true`). When a
    /// vendor CLI owns either side the history cannot be handed over, so the conversation
    /// continues in a copy on the new provider, which opens (returns `false`).
    fn switch_provider(&mut self, provider: &str, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let config = self.project.config.clone();
        let Some(target) = config.providers.get(provider) else {
            self.toast(ToastKind::Error, format!("{provider} is not configured."), cx);
            return false;
        };
        let chat = self.chat(cx);
        let (owner, empty) = {
            let t = chat.thread.lock().unwrap();
            (t.provider_id.clone(), t.messages.is_empty())
        };
        let current = owner.as_deref().and_then(|id| config.providers.get(id));
        let handoff = zest_core::provider::thread_provider_handoff(owner.as_deref(), provider, current, target);
        if empty || handoff != zest_core::provider::ThreadProviderHandoff::Copy {
            let kind = target.kind_tag();
            if let Err(e) = chat.edit(|t| {
                t.reassign_provider(provider, Some(kind));
                Ok(())
            }) {
                self.toast(ToastKind::Error, e.to_string(), cx);
                return false;
            }
            self.toast(ToastKind::Success, format!("This chat now uses {provider}."), cx);
            return true;
        }
        let copy = chat.thread.lock().unwrap().fork_for_provider(provider, Some(target.kind_tag()));
        if let Err(e) = self.project.store.save(&copy) {
            self.toast(ToastKind::Error, e.to_string(), cx);
            return false;
        }
        let from = owner.unwrap_or_default();
        self.add(copy, window, cx);
        self.refresh(cx);
        self.toast(
            ToastKind::Info,
            format!("{from} cannot hand its history to {provider}, so the conversation continues in a copy. The original chat stays on {from}."),
            cx,
        );
        false
    }

    fn panel_body(&self, cx: &mut Context<Self>) -> AnyElement {
        self.panel_body_for(self.panel, "page-body", cx)
    }

    /// `panel`'s content: the page body, or the Workbench panel's beside the chat.
    /// Whether the active chat's browser may show: its panel is on screen and
    /// nothing floats over it. The browser is a native window drawn above
    /// everything Zest draws, so a popover or the palette would sit under it.
    fn browser_on_screen(&self) -> bool {
        self.shows(Panel::Browser) && self.popover.is_none() && self.palette.is_none()
    }

    /// Hides every chat's browser except the one the panel shows this frame.
    fn hide_other_browsers(&self, cx: &App) {
        let shown = self.browser_on_screen();
        for (id, view) in &self.chats {
            if shown && *id == self.active {
                continue;
            }
            if let Some(chat) = view.read(cx).native.as_ref() {
                chat.browser().place(None);
            }
        }
    }

    /// The Browser panel: the chat's browser window, placed over this area.
    fn browser_body(&self, id: &'static str, cx: &mut Context<Self>) -> AnyElement {
        let modifier = if cfg!(target_os = "macos") { "Cmd" } else { "Ctrl" };
        let chat_browser = self.chat(cx).browser();
        let note = match chat_browser.error() {
            Some(error) => format!("The Zest Browser could not start: {error}"),
            None if !browser_pane::EMBEDS => {
                "On this system the Zest Browser opens in its own window.".to_owned()
            }
            None => format!(
                "Type an address above, or click a link in the chat.                  {modifier}+click a link in the chat to open it in your own browser."
            ),
        };
        let browser = self.browser_on_screen().then_some(chat_browser);
        div()
            .id(id)
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(self.browser_bar(cx))
            .child(
                div()
                    .id("browser-page")
                    .flex_1()
                    .min_h_0()
                    .relative()
                    .child(
                        div()
                            .p_3()
                            .text_size(px(13.))
                            .text_color(rgb(theme::muted_foreground()))
                            .child(note),
                    )
            .when_some(browser.filter(|_| browser_pane::EMBEDS), |d, browser| {
                d.child(
                    canvas(
                        move |bounds, window, _| {
                            let place = browser_pane::host_of(window).and_then(|host| {
                                browser_pane::Place::new(
                                    host,
                                    (f32::from(bounds.origin.x), f32::from(bounds.origin.y)),
                                    (f32::from(bounds.size.width), f32::from(bounds.size.height)),
                                    window.scale_factor(),
                                )
                            });
                            browser.place(place);
                        },
                        |_, _, window, _| {
                            // A click anywhere on Zest's own controls takes the
                            // keyboard back from the page.
                            window.on_mouse_event(|_: &MouseDownEvent, phase, window, cx| {
                                if phase == DispatchPhase::Capture
                                    && let Some(host) = browser_pane::host_of(window)
                                {
                                    cx.spawn(async move |_| browser_pane::take_keyboard(host)).detach();
                                }
                            });
                        },
                    )
                    .absolute()
                    .top_0()
                    .left_0()
                    .size_full(),
                )
            }))
            .into_any_element()
    }

    fn panel_body_for(&self, panel: Panel, id: &'static str, cx: &mut Context<Self>) -> AnyElement {
        if panel == Panel::Browser {
            return self.browser_body(id, cx);
        }
        let chat = self.chat(cx);
        let mut body = div()
            .id(id)
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .pb_6()
            .flex()
            .flex_col()
            .gap_2();
        match panel {
            Panel::Profile => body = body.child(self.profile_body(cx)),
            #[cfg(windows)]
            Panel::Computer => body = body.child(self.computer_body(cx)),
            Panel::Appearance => body = body.child(self.appearance_body(cx)),
            Panel::ChatView => body = body.child(self.chat_view_body(cx)),
            Panel::Worktrees => body = body.child(self.worktrees_body(cx)),
            Panel::PullRequests => body = body.child(self.pull_requests_body(cx)),
            Panel::Extras => body = body.child(self.extras_body(cx)),
            Panel::Mcp => body = body.child(self.mcp_body(cx)),
            Panel::Providers => body = body.child(self.providers_body(cx)),
            Panel::Advisor => body = body.child(self.advisor_body(cx)),
            Panel::Activity => body = body.child(self.activity_body(cx)),
            Panel::Outline => body = body.child(self.outline_body(cx)),
            Panel::Changes => body = body.child(self.changes_body(cx)),
            Panel::Jobs => body = body.child(self.jobs_body(cx)),
            Panel::Search => {
                let query = self.filter.read(cx).text.to_lowercase();
                body = body.child(self.filter.clone());
                for &(page, name) in PAGES
                    .iter()
                    .filter(|(p, name)| *p != Panel::Search && name.to_lowercase().contains(&query))
                {
                    body = body.child(button(
                        name,
                        name,
                        cx.listener(move |ws, _, w, cx| ws.page(page, w, cx)),
                    ));
                }
                for row in self
                    .history
                    .iter()
                    .filter(|s| chat_title(s).to_lowercase().contains(&query))
                {
                    let id = row.id.clone();
                    body = body.child(button(
                        SharedString::from(id.clone()),
                        chat_title(row),
                        cx.listener(move |ws, _, w, cx| ws.open(&id, w, cx)),
                    ));
                }
                for (i, hit) in self.hits.iter().enumerate() {
                    let hit = hit.clone();
                    body = body.child(button(
                        ("match", i),
                        format!("{}  ·  {}", hit.title, hit.excerpt),
                        cx.listener(move |ws, _, w, cx| ws.open_hit(&hit, w, cx)),
                    ));
                }
            }
            Panel::Rename => body = body.child(self.filter.clone()),
            Panel::Settings => {
                use crate::theme::{self, Icon, alpha};
                let selected = chat.options.lock().unwrap().clone();
                let busy = self.chats[&self.active].read(cx).turn_active;
                let saved = !chat.thread.lock().unwrap().messages.is_empty();
                let mut page = div().flex().flex_col().gap_6();
                if busy {
                    page = page.child(
                        div()
                            .rounded(px(8.))
                            .border_1()
                            .border_color(alpha(theme::border(), 0.7))
                            .bg(alpha(theme::card(), 0.6))
                            .px_3()
                            .py_2()
                            .text_size(px(12.))
                            .text_color(rgb(theme::muted_foreground()))
                            .child("Model changes are available once the current turn finishes."),
                    );
                }

                let provider_hint = if saved {
                    "Picking another provider moves this chat to it, or continues it in a copy when a coding CLI is involved on either side."
                } else {
                    "Choose which provider powers this chat."
                };
                let mut provider_cards = div().flex().flex_col().gap_2();
                for (id, cfg) in &self.project.config.providers {
                    let is_current = *id == selected.provider;
                    let desc = zest_core::descriptor_from_config(id, cfg);
                    let display_label = provider_display_name(id, cfg);
                    let owns_loop = cfg.owns_agent_loop();
                    let model_count = desc.models.len().max(1);
                    let detail = format!(
                        "{} · {} {}",
                        id,
                        model_count,
                        if model_count == 1 { "model" } else { "models" }
                    );
                    let can_login = matches!(
                        cfg,
                        zest_core::ProviderConfig::CodexOAuth { .. }
                            | zest_core::ProviderConfig::CodexCli { .. }
                            | zest_core::ProviderConfig::ClaudeCode { .. }
                    );
                    let pick_id = id.clone();
                    let login_id = id.clone();
                    let mut row = div()
                        .id(SharedString::from(format!("provider-{id}")))
                        .role(Role::RadioButton)
                        .aria_label(SharedString::from(format!("Provider {display_label}")))
                        .aria_toggled(if is_current {
                            accesskit::Toggled::True
                        } else {
                            accesskit::Toggled::False
                        })
                        .tab_index(0)
                        .cursor_pointer()
                        .px_3()
                        .py(px(10.))
                        .rounded(px(10.))
                        .border_1()
                        .border_color(if is_current {
                            alpha(theme::primary(), 0.85)
                        } else {
                            alpha(theme::border(), 0.8)
                        })
                        .bg(if is_current {
                            alpha(theme::primary(), 0.10)
                        } else {
                            alpha(theme::card(), 0.75)
                        })
                        .hover(|s| {
                            if is_current {
                                s.bg(alpha(theme::primary(), 0.14))
                            } else {
                                s.bg(rgb(theme::card())).border_color(rgb(theme::border()))
                            }
                        })
                        .flex()
                        .items_center()
                        .gap_3()
                        .child(
                            div()
                                .size(px(28.))
                                .flex_none()
                                .rounded(px(7.))
                                .bg(rgb(theme::secondary()))
                                .border_1()
                                .border_color(rgb(theme::border()))
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(theme::provider_icon(id, None, 15.)),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap(px(1.))
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(6.))
                                        .child(
                                            div()
                                                .truncate()
                                                .text_size(px(13.5))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(rgb(theme::foreground()))
                                                .child(display_label),
                                        )
                                        .when(owns_loop, |d| {
                                            d.child(ui::pill(None, "CLI"))
                                        }),
                                )
                                .child(
                                    div()
                                        .truncate()
                                        .text_size(px(11.5))
                                        .text_color(rgb(theme::muted_foreground()))
                                        .child(detail),
                                ),
                        )
                        .on_click(cx.listener(move |ws, _, w, cx| {
                            ws.select_model(&pick_id, None, None, w, cx);
                        }));

                    let offer_login = self.login.is_some() || self.needs_sign_in(id);
                    if is_current && can_login && offer_login {
                        if self.login.is_some() {
                            row = row.child(
                                div()
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                    .child(ui::button(
                                        "cancel-login",
                                        ui::Variant::Outline,
                                        Some(Icon::LoaderCircle),
                                        "Cancel sign-in",
                                        cx.listener(|ws, _, _, cx| {
                                            if let Some(mut login) = ws.login.take() {
                                                let _ = login.kill();
                                            }
                                            ws.toast(ToastKind::Info, "Sign-in cancelled.", cx);
                                            cx.notify();
                                        }),
                                    )),
                            );
                        } else {
                            row = row.child(
                                div()
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                    .child(ui::button(
                                        "login",
                                        ui::Variant::Outline,
                                        None,
                                        "Sign in",
                                        cx.listener(move |ws, _, _, cx| {
                                            ws.start_login_for(login_id.clone(), cx);
                                        }),
                                    )),
                            );
                        }
                    }
                    if is_current {
                        row = row.child(ui::check_badge());
                    }
                    provider_cards = provider_cards.child(row);
                }

                if self.project.config.providers.is_empty() {
                    page = page.child(if self.project.demo {
                        ui::empty_state(
                            Icon::Layers,
                            "Offline demo provider",
                            "Open a project window to choose between connected providers and models.",
                        )
                    } else {
                        ui::empty_state(
                            Icon::Sparkles,
                            "No providers connected yet",
                            "Add a provider in Customize > Providers to choose models and start chatting.",
                        )
                    });
                } else {
                    page = page.child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_3()
                            .child(ui::section_heading("Provider", provider_hint))
                            .child(provider_cards),
                    );
                }

                if let Some(cfg) = self.project.config.providers.get(&selected.provider) {
                    let descriptor = zest_core::descriptor_from_config(&selected.provider, cfg);
                    let current = selected
                        .model
                        .as_deref()
                        .unwrap_or(&descriptor.default_model);
                    let mut models = div().flex().flex_wrap().gap_2();
                    for spec in &descriptor.models {
                        let (provider, model) = (selected.provider.clone(), spec.id.clone());
                        models = models.child(ui::select_chip(
                            SharedString::from(format!("model-{model}")),
                            model.clone(),
                            current == model,
                            cx.listener(move |ws, _, w, cx| {
                                ws.select_model(&provider, Some(model.clone()), None, w, cx)
                            }),
                        ));
                    }
                    page = page.child(
                        div()
                            .border_t_1()
                            .border_color(alpha(theme::border(), 0.6))
                            .pt_5()
                            .flex()
                            .flex_col()
                            .gap_3()
                            .child(ui::section_heading(
                                "Model",
                                "Choose which model answers turns on this provider.",
                            ))
                            .child(models),
                    );

                    if let Some(spec) = descriptor.models.iter().find(|m| m.id == current)
                        && !spec.efforts.is_empty()
                    {
                        let mut efforts = div().flex().flex_wrap().gap_2();
                        for e in &spec.efforts {
                            let (p, model, effort) =
                                (selected.provider.clone(), spec.id.clone(), e.clone());
                            efforts = efforts.child(ui::select_chip(
                                SharedString::from(format!("effort-{e}")),
                                e.clone(),
                                selected.effort.as_deref() == Some(e),
                                cx.listener(move |ws, _, w, cx| {
                                    ws.select_model(
                                        &p,
                                        Some(model.clone()),
                                        Some(effort.clone()),
                                        w,
                                        cx,
                                    )
                                }),
                            ));
                        }
                        page = page.child(
                            div()
                                .border_t_1()
                                .border_color(alpha(theme::border(), 0.6))
                                .pt_5()
                                .flex()
                                .flex_col()
                                .gap_3()
                                .child(ui::section_heading(
                                    "Reasoning effort",
                                    "Higher effort spends more time thinking before answering.",
                                ))
                                .child(efforts),
                        );
                    }
                }

                let mode = chat.policy.lock().unwrap().mode();
                let mode_specs: &[(ApprovalMode, &str, &str)] = &[
                    (
                        ApprovalMode::Manual,
                        "Ask",
                        "Ask before writing files or running commands.",
                    ),
                    (
                        ApprovalMode::Plan,
                        "Plan",
                        "Read-only planning without editing files.",
                    ),
                    (
                        ApprovalMode::AcceptEdits,
                        "Accept edits",
                        "Auto-approve file edits; ask before running commands.",
                    ),
                    (
                        ApprovalMode::Auto,
                        "Auto",
                        "Approve edits and verification checks automatically.",
                    ),
                    (
                        ApprovalMode::Bypass,
                        "Bypass",
                        "Skip approval prompts for this project.",
                    ),
                ];
                let mut modes = div().flex().flex_wrap().gap_2();
                for &(m, title, desc) in mode_specs {
                    let active = mode == m;
                    modes = modes.child(
                        div()
                            .id(m.as_str())
                            .role(Role::RadioButton)
                            .aria_label(SharedString::from(title))
                            .aria_toggled(if active {
                                accesskit::Toggled::True
                            } else {
                                accesskit::Toggled::False
                            })
                            .tab_index(0)
                            .cursor_pointer()
                            .w(px(262.))
                            .p_3()
                            .rounded(px(10.))
                            .border_1()
                            .border_color(if active {
                                alpha(theme::primary(), 0.85)
                            } else {
                                alpha(theme::border(), 0.75)
                            })
                            .bg(if active {
                                alpha(theme::primary(), 0.10)
                            } else {
                                alpha(theme::card(), 0.75)
                            })
                            .hover(|s| {
                                if active {
                                    s.bg(alpha(theme::primary(), 0.14))
                                } else {
                                    s.bg(rgb(theme::card())).border_color(rgb(theme::border()))
                                }
                            })
                            .flex()
                            .items_start()
                            .justify_between()
                            .gap_2()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .gap(px(2.))
                                    .child(
                                        div()
                                            .text_size(px(13.))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(theme::foreground()))
                                            .child(title),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.))
                                            .line_height(px(16.))
                                            .text_color(rgb(theme::muted_foreground()))
                                            .child(desc),
                                    ),
                            )
                            .when(active, |d| d.child(ui::check_badge()))
                            .on_click(cx.listener(move |ws, _, _, cx| {
                                ws.set_approval_mode(m, true, cx);
                            })),
                    );
                }
                page = page.child(
                    div()
                        .border_t_1()
                        .border_color(alpha(theme::border(), 0.6))
                        .pt_5()
                        .flex()
                        .flex_col()
                        .gap_3()
                        .child(ui::section_heading(
                            "Tool permissions",
                            "Control when Zest asks for confirmation before editing files or running commands.",
                        ))
                        .child(modes),
                );
                body = body.child(page);
            }
            Panel::Files => {
                if !self.directory.is_empty() || self.preview.is_some() {
                    body = body.child(button(
                        "up-dir",
                        "Up",
                        cx.listener(|ws, _, _, cx| {
                            let directory = if ws.preview.is_some() {
                                ws.directory.clone()
                            } else {
                                ws.directory
                                    .rsplit_once('/')
                                    .map(|p| p.0.to_owned())
                                    .unwrap_or_default()
                            };
                            ws.browse(directory, true, cx);
                        }),
                    ));
                }
                if let Some(file) = &self.preview {
                    let abs_file = self.project.path.join(&file.path);
                    let line = self.preview_line;
                    let header_label = match line {
                        Some(n) => format!("{}:{n}", file.path),
                        None => file.path.clone(),
                    };
                    body = body
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    div()
                                        .font_family(MONO)
                                        .text_size(px(12.5))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(rgb(crate::theme::foreground()))
                                        .child(header_label),
                                )
                                .child(crate::ui::button(
                                    "open-preview-in-editor",
                                    crate::ui::Variant::Outline,
                                    Some(crate::theme::Icon::ExternalLink),
                                    "Open in Editor",
                                    cx.listener(move |ws, _, _, cx| {
                                        ws.open_in_editor_target(abs_file.clone(), line, cx);
                                    }),
                                )),
                        )
                        .child(
                            div()
                                .font_family(MONO)
                                .text_size(px(13.))
                                .child(file.content.clone()),
                        );
                    if file.truncated {
                        body = body.child(format!(
                            "Preview truncated ({} bytes on disk)",
                            file.byte_count
                        ));
                    }
                } else {
                    body = body.child(if self.directory.is_empty() {
                        "Project files".into()
                    } else {
                        self.directory.clone()
                    });
                    if !self.report.is_empty() {
                        body = body.child(self.report.clone());
                    }
                    for (index, entry) in self.entries.iter().enumerate() {
                        let path = entry.path.clone();
                        let folder = entry.kind == "directory";
                        let label = if folder {
                            format!("{}/", entry.name)
                        } else {
                            entry.name.clone()
                        };
                        body = body.child(button(
                            ("entry", index),
                            label,
                            cx.listener(move |ws, _, _, cx| ws.browse(path.clone(), folder, cx)),
                        ));
                    }
                }
            }
            Panel::Commands => {
                use crate::theme::{self, Icon, alpha};
                let commands =
                    zest_core::list_slash_commands(&self.project.skills, &self.project.mcp);
                let mut page = div().flex().flex_col().gap_4().child(ui::section_heading(
                    "Skills & slash commands",
                    "Prompt shortcuts from local skills and connected MCP servers. Click any command to insert it into the composer.",
                ));
                if commands.is_empty() {
                    page = page.child(ui::empty_state(
                        Icon::Plug,
                        "No skills or MCP commands yet",
                        "Add a skill under .zest/skills or enable an MCP server to see slash commands here.",
                    ));
                } else {
                    let mut card = ui::card()
                        .rounded(px(10.))
                        .overflow_hidden()
                        .flex()
                        .flex_col();
                    for (i, cmd) in commands.into_iter().enumerate() {
                        let name = cmd.name;
                        let desc = cmd.description;
                        let insert_name = name.clone();
                        card = card.child(
                            div()
                                .id(("slash", i))
                                .role(Role::Button)
                                .aria_label(SharedString::from(format!("/{name} {desc}")))
                                .tab_index(0)
                                .cursor_pointer()
                                .px_3()
                                .py(px(10.))
                                .when(i > 0, |d| {
                                    d.border_t_1().border_color(alpha(theme::border(), 0.6))
                                })
                                .hover(|s| s.bg(alpha(theme::secondary(), 0.65)))
                                .flex()
                                .items_center()
                                .gap_3()
                                .child(
                                    div()
                                        .flex_none()
                                        .px_2()
                                        .py(px(2.))
                                        .rounded(px(6.))
                                        .bg(rgb(theme::secondary()))
                                        .border_1()
                                        .border_color(alpha(theme::border(), 0.8))
                                        .font_family(MONO)
                                        .text_size(px(12.))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(rgb(theme::foreground()))
                                        .child(format!("/{name}")),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .text_size(px(12.5))
                                        .text_color(rgb(theme::muted_foreground()))
                                        .child(desc),
                                )
                                .child(theme::icon(Icon::ChevronRight, 14.))
                                .on_click(cx.listener(move |ws, _, w, cx| {
                                    ws.page(Panel::Chat, w, cx);
                                    let composer = ws.chats[&ws.active].read(cx).composer.clone();
                                    composer.update(cx, |c, cx| {
                                        c.replace_text_in_range(None, &format!("/{insert_name} "), w, cx)
                                    });
                                })),
                        );
                    }
                    page = page.child(card);
                }
                body = body.child(page);
            }
            Panel::Delegation => body = body.child(self.board_body(cx)),
            Panel::Checkpoints => {
                let t = chat.thread.lock().unwrap();
                if !self.chats[&self.active].read(cx).turn_active && !t.agent_messages.is_empty() {
                    body = body.child(button(
                        "compact",
                        "Compact context",
                        cx.listener(|ws, _, w, cx| {
                            ws.chats[&ws.active].update(cx, |r, cx| {
                                if !r.turn_active && r.cmd_tx.send(Cmd::Compact).is_ok() {
                                    r.turn_active = true;
                                    r.compacting = true;
                                    r.note = "Compacting context…".into();
                                    cx.notify();
                                }
                            });
                            ws.page(Panel::Chat, w, cx);
                        }),
                    ));
                }
                if t.checkpoints.is_empty() {
                    body = body.child(crate::ui::hint("This chat has no checkpoints."));
                }
                let busy = self.chats[&self.active].read(cx).turn_active;
                for cp in t.checkpoints.iter().rev() {
                    body = body.child(self.checkpoint_row(cp, busy, cx));
                }
            }
            Panel::Usage => {
                use crate::theme::{self, Icon, alpha};
                let snap = self.project.ledger.lock().unwrap().snapshot();
                let checking_quota = self.report == "Checking provider quota…";
                let total_reqs: u64 = snap.providers.iter().map(|p| p.measured.requests).sum();
                let total_in: u64 = snap.providers.iter().map(|p| p.measured.input_tokens).sum();
                let total_out: u64 = snap.providers.iter().map(|p| p.measured.output_tokens).sum();
                let max_tokens: u64 = snap
                    .providers
                    .iter()
                    .map(|p| p.measured.input_tokens + p.measured.output_tokens)
                    .max()
                    .unwrap_or(0);

                let metric_tile = |label: &'static str, value: String, hint: &'static str| {
                    ui::card()
                        .rounded(px(10.))
                        .flex_1()
                        .min_w(px(160.))
                        .p_3()
                        .flex()
                        .flex_col()
                        .gap(px(4.))
                        .child(
                            div()
                                .text_size(px(10.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(theme::muted_foreground()))
                                .child(label),
                        )
                        .child(
                            div()
                                .text_size(px(22.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(theme::foreground()))
                                .child(value),
                        )
                        .child(
                            div()
                                .text_size(px(11.))
                                .text_color(rgb(theme::muted_foreground()))
                                .child(hint),
                        )
                };

                let mut page = div().flex().flex_col().gap_5().child(
                    div()
                        .flex()
                        .items_start()
                        .justify_between()
                        .gap_3()
                        .child(ui::section_heading(
                            "Usage & quotas",
                            "Local token counts recorded by Zest on this computer. Not a billing statement.",
                        ))
                        .when(!self.project.demo, |d| {
                            d.child(ui::button(
                                "quota",
                                ui::Variant::Outline,
                                Some(if checking_quota {
                                    Icon::LoaderCircle
                                } else {
                                    Icon::RefreshCw
                                }),
                                if checking_quota {
                                    "Checking quota…"
                                } else {
                                    "Check provider quota"
                                },
                                cx.listener(|ws, _, _, cx| ws.check_quota(cx)),
                            ))
                        }),
                );

                page = page.child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap_3()
                        .child(metric_tile("REQUESTS", total_reqs.to_string(), "Measured turns"))
                        .child(metric_tile("INPUT TOKENS", format_tokens(total_in), "Prompt + context"))
                        .child(metric_tile("OUTPUT TOKENS", format_tokens(total_out), "Generated replies")),
                );

                if snap.providers.is_empty() {
                    page = page.child(ui::empty_state(
                        Icon::Gauge,
                        "Nothing recorded yet",
                        "Send a turn in any chat and Zest will track token counts and provider shares here.",
                    ));
                } else {
                    let mut providers_card = ui::card()
                        .rounded(px(10.))
                        .p_4()
                        .flex()
                        .flex_col()
                        .gap_4()
                        .child(
                            div()
                                .text_size(px(12.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(theme::foreground()))
                                .child("By provider"),
                        );
                    for p in &snap.providers {
                        let tokens = p.measured.input_tokens + p.measured.output_tokens;
                        let frac = if max_tokens > 0 {
                            (tokens as f32 / max_tokens as f32).clamp(0.04, 1.0)
                        } else {
                            0.04
                        };
                        providers_card = providers_card.child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(6.))
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .gap_2()
                                        .child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .gap_2()
                                                .child(theme::provider_icon(&p.provider_id, None, 14.))
                                                .child(
                                                    div()
                                                        .text_size(px(13.))
                                                        .font_weight(FontWeight::MEDIUM)
                                                        .text_color(rgb(theme::foreground()))
                                                        .child(p.provider_id.clone()),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(12.))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(rgb(theme::foreground()))
                                                .child(format!("{} tokens", format_tokens(tokens))),
                                        ),
                                )
                                .child(
                                    div()
                                        .h(px(4.))
                                        .w_full()
                                        .rounded_full()
                                        .bg(alpha(theme::border(), 0.5))
                                        .overflow_hidden()
                                        .child(
                                            div()
                                                .h_full()
                                                .w(relative(frac))
                                                .rounded_full()
                                                .bg(rgb(theme::primary())),
                                        ),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.5))
                                        .text_color(rgb(theme::muted_foreground()))
                                        .child(format!(
                                            "{} requests · {} in · {} out",
                                            p.measured.requests,
                                            format_tokens(p.measured.input_tokens),
                                            format_tokens(p.measured.output_tokens)
                                        )),
                                ),
                        );
                    }
                    page = page.child(providers_card);
                }

                if checking_quota {
                    page = page.child(ui::loading_row("quota-loading", "Checking provider quota…"));
                } else if !self.report.is_empty() && self.report != snap
                    .providers
                    .iter()
                    .map(|p| {
                        format!(
                            "{}\n{} requests  ·  {} input tokens  ·  {} output tokens",
                            p.provider_id,
                            p.measured.requests,
                            p.measured.input_tokens,
                            p.measured.output_tokens
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n\n")
                {
                    page = page.child(
                        ui::card()
                            .rounded(px(10.))
                            .p_3()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        div()
                                            .text_size(px(12.5))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .child("Live provider quota"),
                                    )
                                    .child(ui::icon_button(
                                        "copy-report",
                                        Icon::Copy,
                                        "Copy quota report",
                                        cx.listener(|ws, _, _, cx| {
                                            cx.write_to_clipboard(ClipboardItem::new_string(
                                                ws.report.clone(),
                                            ));
                                            ws.toast(ToastKind::Info, "Copied to clipboard", cx);
                                        }),
                                    )),
                            )
                            .child(
                                div()
                                    .font_family(MONO)
                                    .text_size(px(12.))
                                    .line_height(px(19.))
                                    .text_color(rgb(theme::secondary_foreground()))
                                    .child(self.report.clone()),
                            ),
                    );
                }

                body = body.child(page);
            }
            _ => {
                if !self.report.is_empty() {
                    body = body.child(
                        div()
                            .relative()
                            .rounded(px(8.))
                            .border_1()
                            .border_color(rgb(crate::theme::border()))
                            .bg(rgb(crate::theme::input_bg()))
                            .p(px(10.))
                            .pr_10()
                            .font_family(MONO)
                            .text_size(px(12.))
                            .line_height(px(19.))
                            .text_color(rgb(crate::theme::secondary_foreground()))
                            .child(self.report.clone())
                            .child(
                                div().absolute().top_1().right_1().child(crate::ui::icon_button(
                                    "copy-report",
                                    crate::theme::Icon::Copy,
                                    "Copy",
                                    cx.listener(|ws, _, _, cx| {
                                        cx.write_to_clipboard(ClipboardItem::new_string(ws.report.clone()));
                                    }),
                                )),
                            ),
                    );
                }
            }
        }
        body.into_any_element()
    }

    fn pick_project(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let current_window = window.window_handle();
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Open project".into()),
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = paths.await {
                if let Some(path) = paths.into_iter().next() {
                    let result = cx.update(|cx| {
                        let project = Project::open(path, false).map_err(|e| e.to_string())?;
                        launcher::record_recent_project(&project.registry_dir, &project.path);
                        current_window
                            .update(cx, |_, w, cx| {
                                w.replace_root(cx, |w, cx| Workspace::new(project, w, cx));
                            })
                            .map_err(|e| e.to_string())
                    });
                    if let Err(e) = result {
                        let _ = this.update(cx, |ws, cx| {
                            ws.toast(ToastKind::Error, e, cx);
                            cx.notify();
                        });
                    }
                }
            }
        })
        .detach();
    }

    fn open_in_editor_target(&mut self, path: PathBuf, line: Option<usize>, cx: &mut Context<Self>) {
        let task = native::executor().spawn_blocking(move || open_path_in_editor(&path, line));
        cx.spawn(async move |this, cx| {
            if let Ok(Err(err)) = task.await {
                let _ = this.update(cx, |ws, cx| {
                    ws.toast(ToastKind::Error, err, cx);
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn load_changes(&mut self, cx: &mut Context<Self>) {
        self.report_epoch += 1;
        let epoch = self.report_epoch;
        let path = self.project.path.clone();
        let context = self
            .chat(cx)
            .thread
            .lock()
            .unwrap()
            .git_context
            .clone()
            .unwrap_or_default();
        self.report = "Reading Git changes…".into();
        let task = native::executor().spawn(async move {
            zest_core::workspace_changes::inspect(
                path,
                context.start_commit.as_deref(),
                context.base_branch.as_deref(),
            )
            .await
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |ws, cx| {
                if ws.report_epoch != epoch {
                    return;
                }
                match result {
                    Ok(Ok(snapshot)) => {
                        ws.report = if snapshot.unavailable {
                            "Git changes unavailable for this folder.".to_string()
                        } else if snapshot.changed_files.is_empty() {
                            "Working tree clean.".to_string()
                        } else {
                            format!(
                                "{} files  ·  +{}  −{}\n\n{}\n\n{}{}",
                                snapshot.changed_files.len(),
                                snapshot.additions,
                                snapshot.deletions,
                                snapshot
                                    .changed_files
                                    .iter()
                                    .map(|f| format!("{}  {}", f.status, f.path))
                                    .collect::<Vec<_>>()
                                    .join("\n"),
                                snapshot.diff,
                                if snapshot.truncated {
                                    "\n[Patch truncated]"
                                } else {
                                    ""
                                }
                            )
                        };
                        let keep_selected = ws
                            .changes
                            .selected_file
                            .as_ref()
                            .is_some_and(|sel| snapshot.changed_files.iter().any(|f| &f.path == sel));
                        if !keep_selected {
                            ws.changes.selected_file =
                                snapshot.changed_files.first().map(|f| f.path.clone());
                        }
                        ws.changes.review.load(&snapshot);
                        ws.changes.snapshot = Some(snapshot);
                    }
                    Ok(Err(e)) => {
                        ws.report = e.to_string();
                        ws.changes.snapshot = None;
                    }
                    Err(e) => {
                        ws.report = e.to_string();
                        ws.changes.snapshot = None;
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn run_git_commit(&mut self, message: String, cx: &mut Context<Self>) {
        let message = message.trim().to_string();
        if message.is_empty() || self.changes.busy_action.is_some() || self.project.demo {
            return;
        }
        let root = self.project.path.clone();
        self.changes.busy_action = Some("Committing…");
        self.changes.action_notice = None;
        cx.notify();
        let task = native::executor()
            .spawn(async move { zest_core::workspace_changes::stage_all_and_commit(root, &message).await });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |ws, cx| {
                ws.changes.busy_action = None;
                match result {
                    Ok(Ok(summary)) => {
                        ws.changes.action_notice = Some((false, summary.clone()));
                        ws.changes.commit_input.update(cx, |c, cx| {
                            c.text.clear();
                            c.sel = 0..0;
                            cx.notify();
                        });
                        ws.toast(ToastKind::Info, summary, cx);
                        ws.load_changes(cx);
                        if let Some(chat_root) = ws.chats.get(&ws.active).cloned() {
                            chat_root.update(cx, |r, cx| r.refresh_git_stats(cx));
                        }
                    }
                    Ok(Err(e)) => {
                        let msg = e.to_string();
                        ws.changes.action_notice = Some((true, msg.clone()));
                        ws.toast(ToastKind::Error, msg, cx);
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        ws.changes.action_notice = Some((true, msg.clone()));
                        ws.toast(ToastKind::Error, msg, cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn run_git_push(&mut self, cx: &mut Context<Self>) {
        if self.changes.busy_action.is_some() || self.project.demo {
            return;
        }
        let root = self.project.path.clone();
        self.changes.busy_action = Some("Pushing…");
        self.changes.action_notice = None;
        cx.notify();
        let task = native::executor()
            .spawn(async move { zest_core::workspace_changes::push_current_branch(root).await });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |ws, cx| {
                ws.changes.busy_action = None;
                match result {
                    Ok(Ok(summary)) => {
                        ws.changes.action_notice = Some((false, summary.clone()));
                        ws.toast(ToastKind::Info, summary, cx);
                        ws.load_changes(cx);
                    }
                    Ok(Err(e)) => {
                        let msg = e.to_string();
                        ws.changes.action_notice = Some((true, msg.clone()));
                        ws.toast(ToastKind::Error, msg, cx);
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        ws.changes.action_notice = Some((true, msg.clone()));
                        ws.toast(ToastKind::Error, msg, cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn run_git_create_pr(&mut self, cx: &mut Context<Self>) {
        if self.changes.busy_action.is_some() || self.project.demo {
            return;
        }
        let root = self.project.path.clone();
        let title = self.changes.commit_input.read(cx).text.trim().to_string();
        self.changes.busy_action = Some("Creating PR…");
        self.changes.action_notice = None;
        cx.notify();
        let task = native::executor().spawn(async move {
            zest_core::workspace_changes::create_pull_request(root, &title, "").await
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |ws, cx| {
                ws.changes.busy_action = None;
                match result {
                    Ok(Ok(url)) => {
                        ws.changes.action_notice = Some((false, format!("PR created: {url}")));
                        ws.toast(ToastKind::Info, format!("Pull request created: {url}"), cx);
                        if url.starts_with("http://") || url.starts_with("https://") {
                            cx.open_url(&url);
                        }
                    }
                    Ok(Err(e)) => {
                        let msg = e.to_string();
                        ws.changes.action_notice = Some((true, msg.clone()));
                        ws.toast(ToastKind::Error, msg, cx);
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        ws.changes.action_notice = Some((true, msg.clone()));
                        ws.toast(ToastKind::Error, msg, cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Asks the chat's model for a commit message, pull request text and, on
    /// the default branch, a branch name, and fills the Changes fields with them.
    /// Nothing runs until **Commit, push & open PR**.
    pub(crate) fn draft_ship(&mut self, cx: &mut Context<Self>) {
        if self.changes.busy_action.is_some() || self.project.demo {
            return;
        }
        let chat = self.chat(cx);
        let root = self.project.path.clone();
        self.changes.busy_action = Some("Drafting…");
        self.changes.action_notice = None;
        cx.notify();
        let task = native::executor().spawn(async move {
            // The draft turn needs no transcript events; the agent only lends its provider.
            let (events, _ignored) = futures::channel::mpsc::unbounded();
            let (agent, _, _) = chat.agent(&events)?;
            let request = chat.thread.lock().ok().and_then(|t| t.title.clone()).unwrap_or_default();
            let context = zest_core::ship::draft_context(&root, &request).await?;
            zest_core::ship::draft(agent.provider(), &agent.model, &context).await
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |ws, cx| {
                ws.changes.busy_action = None;
                match result {
                    Ok(Ok(draft)) => {
                        set_field(&ws.changes.commit_input, &draft.commit_message, cx);
                        set_field(&ws.changes.pr_title_input, &draft.pr_title, cx);
                        set_field(&ws.changes.pr_body_input, &draft.pr_body, cx);
                        set_field(&ws.changes.branch_input, &draft.branch, cx);
                        ws.changes.action_notice = Some((
                            false,
                            "Draft ready. Edit anything, then Commit, push & open PR.".into(),
                        ));
                    }
                    Ok(Err(e)) => ws.ship_failed(format!("Could not draft: {e}"), cx),
                    Err(e) => ws.ship_failed(format!("Could not draft: {e}"), cx),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Creates the branch when one is named, commits everything but likely
    /// secrets, pushes, opens (or finds) the pull request and links it to the chat.
    fn run_ship(&mut self, cx: &mut Context<Self>) {
        if self.changes.busy_action.is_some() || self.project.demo {
            return;
        }
        let read = |field: &Entity<Composer>| field.read(cx).text.trim().to_string();
        let plan = zest_core::ship::ShipPlan {
            commit_message: read(&self.changes.commit_input),
            pr_title: read(&self.changes.pr_title_input),
            pr_body: read(&self.changes.pr_body_input),
            branch: read(&self.changes.branch_input),
            open_pr: true,
        };
        if plan.commit_message.is_empty() {
            self.ship_failed("Write a commit message first, or use Draft with AI.".into(), cx);
            return;
        }
        let chat = self.chat(cx);
        let root = self.project.path.clone();
        self.changes.busy_action = Some("Shipping…");
        self.changes.action_notice = None;
        cx.notify();
        let task = native::executor().spawn(async move {
            let outcome = zest_core::ship::ship(&root, &plan).await?;
            let branch = outcome.branch.clone();
            let pull_request = outcome.pull_request.clone();
            // The branch strip and the Pull requests page read these.
            chat.edit(|t| {
                let context = t.git_context.get_or_insert_with(Default::default);
                context.branch = Some(branch);
                if pull_request.is_some() {
                    context.pull_request = pull_request;
                }
                Ok(())
            })?;
            Ok::<_, zest_core::HarnessError>(outcome)
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |ws, cx| {
                ws.changes.busy_action = None;
                match result {
                    Ok(Ok(outcome)) => {
                        let mut notice = match &outcome.commit {
                            Some(_) => format!("Committed and pushed `{}`.", outcome.branch),
                            None => format!("Pushed `{}`.", outcome.branch),
                        };
                        if !outcome.left_out.is_empty() {
                            notice.push_str(&format!(
                                " Left out likely secrets: {}.",
                                outcome.left_out.join(", ")
                            ));
                        }
                        if let Some(url) = &outcome.pr_url {
                            notice.push_str(&format!(" Pull request: {url}"));
                        }
                        for field in [
                            &ws.changes.commit_input,
                            &ws.changes.pr_title_input,
                            &ws.changes.pr_body_input,
                            &ws.changes.branch_input,
                        ] {
                            set_field(field, "", cx);
                        }
                        ws.changes.action_notice = Some((false, notice.clone()));
                        ws.toast(ToastKind::Info, notice, cx);
                        if let Some(url) = outcome.pr_url.as_deref()
                            && (url.starts_with("https://") || url.starts_with("http://"))
                        {
                            cx.open_url(url);
                        }
                        ws.branch = Some(outcome.branch);
                        ws.load_changes(cx);
                        if let Some(chat_root) = ws.chats.get(&ws.active).cloned() {
                            chat_root.update(cx, |r, cx| r.refresh_git_stats(cx));
                        }
                    }
                    Ok(Err(e)) => ws.ship_failed(e.to_string(), cx),
                    Err(e) => ws.ship_failed(e.to_string(), cx),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn ship_failed(&mut self, message: String, cx: &mut Context<Self>) {
        self.changes.action_notice = Some((true, message.clone()));
        self.toast(ToastKind::Error, message, cx);
    }

    fn changes_body(&self, cx: &mut Context<Self>) -> AnyElement {
        use crate::theme::{self, Icon, alpha};
        use crate::ui::{self, Variant};
        let mut page = div().flex().flex_col().gap_4();

        let project_root = self.project.path.clone();
        let branch = self
            .changes
            .snapshot
            .as_ref()
            .and_then(|s| s.branch.clone())
            .or_else(|| self.branch.clone());
        let stats_summary = self.changes.snapshot.as_ref().map(|s| {
            (s.changed_files.len(), s.additions, s.deletions, s.unavailable)
        });

        let mut header_actions = div().flex().flex_wrap().items_center().gap_2();
        header_actions = header_actions
            .child(ui::button(
                "changes-refresh",
                Variant::Outline,
                Some(Icon::RefreshCw),
                "Refresh",
                cx.listener(|ws, _, _, cx| ws.load_changes(cx)),
            ))
            .child(ui::button(
                "changes-open-editor",
                Variant::Outline,
                Some(Icon::ExternalLink),
                "Open in Editor",
                cx.listener(move |ws, _, _, cx| {
                    ws.open_in_editor_target(project_root.clone(), None, cx);
                }),
            ));

        let mut header_left = div().flex().flex_wrap().items_center().gap_2();
        if let Some(b) = branch {
            header_left = header_left.child(ui::pill(Some(Icon::GitBranch), b));
        }
        if let Some((count, add, del, false)) = stats_summary {
            header_left = header_left.child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .text_size(px(12.))
                    .text_color(rgb(theme::muted_foreground()))
                    .child(format!("{count} {}", if count == 1 { "file" } else { "files" }))
                    .child(div().text_color(rgb(theme::primary())).child(format!("+{add}")))
                    .child(div().text_color(rgb(theme::destructive())).child(format!("−{del}"))),
            );
        }

        page = page.child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap_2()
                .child(header_left)
                .child(header_actions),
        );

        let git_available = self
            .changes
            .snapshot
            .as_ref()
            .is_some_and(|s| !s.unavailable);
        let has_changes = self
            .changes
            .snapshot
            .as_ref()
            .is_some_and(|s| !s.changed_files.is_empty());

        if !self.project.demo && git_available {
            let busy = self.changes.busy_action;
            let commit_text = self.changes.commit_input.read(cx).text.trim().to_string();
            let can_commit = busy.is_none() && has_changes && !commit_text.is_empty();
            let mut actions_card = ui::card()
                .rounded(px(10.))
                .p_3()
                .flex()
                .flex_col()
                .gap_2()
                .child(self.changes.commit_input.clone())
                .child(self.changes.pr_title_input.clone())
                .child(self.changes.pr_body_input.clone())
                .child(self.changes.branch_input.clone())
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap_2()
                        .child(ui::button(
                            "git-draft-ship",
                            Variant::Outline,
                            Some(Icon::Sparkles),
                            if busy == Some("Drafting…") {
                                "Drafting…"
                            } else {
                                "Draft with AI"
                            },
                            cx.listener(|ws, _, _, cx| ws.draft_ship(cx)),
                        ))
                        .child(ui::button(
                            "git-ship",
                            Variant::Primary,
                            Some(Icon::GitPullRequest),
                            if busy == Some("Shipping…") {
                                "Shipping…"
                            } else {
                                "Commit, push & open PR"
                            },
                            cx.listener(|ws, _, _, cx| ws.run_ship(cx)),
                        ))
                        .child(
                            div().when(!can_commit, |d| d.opacity(0.5)).child(ui::button(
                                "git-commit-all",
                                Variant::Outline,
                                Some(Icon::GitCommitHorizontal),
                                if busy == Some("Committing…") {
                                    "Committing…"
                                } else {
                                    "Stage & Commit"
                                },
                                cx.listener(move |ws, _, _, cx| {
                                    if can_commit {
                                        let msg = ws.changes.commit_input.read(cx).text.clone();
                                        ws.run_git_commit(msg, cx);
                                    }
                                }),
                            )),
                        )
                        .child(ui::button(
                            "git-push-branch",
                            Variant::Outline,
                            Some(Icon::ArrowUp),
                            if busy == Some("Pushing…") {
                                "Pushing…"
                            } else {
                                "Push"
                            },
                            cx.listener(|ws, _, _, cx| ws.run_git_push(cx)),
                        ))
                        .child(ui::button(
                            "git-create-pr",
                            Variant::Outline,
                            Some(Icon::GitPullRequest),
                            if busy == Some("Creating PR…") {
                                "Creating PR…"
                            } else {
                                "Create PR"
                            },
                            cx.listener(|ws, _, _, cx| ws.run_git_create_pr(cx)),
                        )),
                );
            if let Some((is_err, msg)) = &self.changes.action_notice {
                actions_card = actions_card.child(
                    div()
                        .text_size(px(12.))
                        .text_color(rgb(if *is_err {
                            theme::destructive()
                        } else {
                            theme::muted_foreground()
                        }))
                        .child(msg.clone()),
                );
            }
            page = page.child(actions_card);
        }

        let Some(snapshot) = &self.changes.snapshot else {
            return page
                .child(ui::hint(if self.report.is_empty() {
                    "Reading Git changes…".to_string()
                } else {
                    self.report.clone()
                }))
                .into_any_element();
        };

        if snapshot.unavailable {
            return page
                .child(ui::empty_state(
                    Icon::FileDiff,
                    "Git changes unavailable",
                    "This folder is not inside a Git working tree.",
                ))
                .into_any_element();
        }

        if snapshot.changed_files.is_empty() {
            return page
                .child(ui::empty_state(
                    Icon::Check,
                    "Working tree clean",
                    "Modified and untracked files appear here with per-file diffs and quick commit/push actions.",
                ))
                .into_any_element();
        }

        let mut file_list = ui::card()
            .rounded(px(10.))
            .p_2()
            .flex()
            .flex_col()
            .gap(px(2.));
        let all_selected = self.changes.selected_file.is_none();
        file_list = file_list.child(
            div()
                .id("changes-all-files")
                .role(Role::Button)
                .aria_label(format!("All changed files ({})", snapshot.changed_files.len()))
                .tab_index(0)
                .cursor_pointer()
                .px_2()
                .py(px(5.))
                .rounded(px(6.))
                .when(all_selected, |d| d.bg(alpha(theme::primary(), 0.16)))
                .hover(|s| s.bg(alpha(theme::secondary(), 0.75)))
                .text_size(px(12.))
                .font_weight(if all_selected { FontWeight::SEMIBOLD } else { FontWeight::MEDIUM })
                .text_color(rgb(theme::foreground()))
                .child(format!("All changed files ({})", snapshot.changed_files.len()))
                .on_click(cx.listener(|ws, _, _, cx| {
                    ws.changes.selected_file = None;
                    cx.notify();
                })),
        );

        for (index, file) in snapshot.changed_files.iter().enumerate() {
            let selected = self.changes.selected_file.as_deref() == Some(file.path.as_str());
            let file_path = file.path.clone();
            let abs_path = self.project.path.join(&file.path);
            let badge = match file.status.as_str() {
                "added" => ("A", theme::primary()),
                "deleted" => ("D", theme::destructive()),
                "renamed" => ("R", theme::WARNING),
                "untracked" => ("?", theme::muted_foreground()),
                _ => ("M", theme::link()),
            };
            file_list = file_list.child(
                div()
                    .id(SharedString::from(format!("changes-file-{index}")))
                    .role(Role::Button)
                    .aria_label(file.path.clone())
                    .tab_index(0)
                    .cursor_pointer()
                    .px_2()
                    .py(px(5.))
                    .rounded(px(6.))
                    .flex()
                    .items_center()
                    .gap_2()
                    .when(selected, |d| d.bg(alpha(theme::primary(), 0.16)))
                    .hover(|s| s.bg(alpha(theme::secondary(), 0.75)))
                    .on_click(cx.listener(move |ws, _, _, cx| {
                        ws.changes.selected_file = Some(file_path.clone());
                        cx.notify();
                    }))
                    .child(
                        div()
                            .w(px(16.))
                            .font_family(MONO)
                            .text_size(px(11.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(badge.1))
                            .child(badge.0),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .font_family(MONO)
                            .text_size(px(12.))
                            .text_color(rgb(theme::foreground()))
                            .child(file.path.clone()),
                    )
                    .when(file.additions > 0, |d| {
                        d.child(
                            div()
                                .text_size(px(11.))
                                .text_color(rgb(theme::primary()))
                                .child(format!("+{}", file.additions)),
                        )
                    })
                    .when(file.deletions > 0, |d| {
                        d.child(
                            div()
                                .text_size(px(11.))
                                .text_color(rgb(theme::destructive()))
                                .child(format!("−{}", file.deletions)),
                        )
                    })
                    .child(ui::icon_button_xs(
                        SharedString::from(format!("changes-open-file-{index}")),
                        Icon::ExternalLink,
                        "Open in Editor",
                        cx.listener(move |ws, _, _, cx| {
                            ws.open_in_editor_target(abs_path.clone(), None, cx);
                        }),
                    )),
            );
        }
        page = page.child(file_list);

        page = page.child(self.review_body(cx));
        if snapshot.truncated {
            page = page.child(ui::hint(
                "The patch was cut off at its size limit. Open a file in the editor to see the rest.",
            ));
        }
        page.into_any_element()
    }

    /// Removes a project action from the list: deletes it from `.zest/actions.toml`, or hides a
    /// detected one there.
    pub(super) fn remove_project_action(&mut self, name: &str, cx: &mut Context<Self>) {
        self.remove_action_confirm = None;
        match zest_core::jobs::remove_project_action(&self.project.path, name) {
            Ok(zest_core::jobs::RemovedAction::Deleted) => {
                self.toast(ToastKind::Success, format!("Removed {name} from .zest/actions.toml."), cx)
            }
            Ok(zest_core::jobs::RemovedAction::Hidden) => self.toast(
                ToastKind::Success,
                format!("Hid {name}. Take it out of hidden in .zest/actions.toml to bring it back."),
                cx,
            ),
            Err(e) => self.toast(ToastKind::Error, e, cx),
        }
        self.project_actions = zest_core::jobs::discover_project_actions(&self.project.path);
        cx.notify();
    }

    /// Starts a project check/run action as a tracked background job and switches to Jobs.
    pub(super) fn run_project_action(
        &mut self,
        action: zest_core::jobs::ProjectAction,
        cx: &mut Context<Self>,
    ) {
        if self.project.demo {
            return;
        }
        let jobs = self.project.jobs.clone();
        let root = self.project.path.clone();
        let thread = self.active.clone();
        let label = format!("{} ({})", action.name, action.command);
        let command = action.command.clone();
        self.reveal_tool(Panel::Jobs);
        cx.notify();
        let task = native::executor().spawn(async move {
            jobs.start_process(&command, &root, "action", label, Some(thread))
                .await
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |ws, cx| {
                match result {
                    Ok(Ok(snapshot)) => {
                        ws.selected_job = Some(snapshot.id);
                    }
                    Ok(Err(e)) => ws.toast(ToastKind::Error, format!("Could not start action: {e}"), cx),
                    Err(e) => ws.toast(ToastKind::Error, format!("Could not start action: {e}"), cx),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn stop_job(&mut self, job_id: String, cx: &mut Context<Self>) {
        let jobs = self.project.jobs.clone();
        let thread = self.active.clone();
        let task = native::executor().spawn(async move {
            jobs.kill(&job_id, Some(&thread), Some("Stopped from Workbench"))
                .await
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |ws, cx| {
                match result {
                    Ok(Ok(_)) => {}
                    Ok(Err(e)) => ws.toast(ToastKind::Error, format!("Could not stop job: {e}"), cx),
                    Err(e) => ws.toast(ToastKind::Error, format!("Could not stop job: {e}"), cx),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn jobs_body(&self, cx: &mut Context<Self>) -> AnyElement {
        use crate::theme::{self, Icon, alpha};
        use crate::ui::{self, Variant};
        use zest_core::jobs::JobStatus;

        let mut page = div().flex().flex_col().gap_4();

        // Quick-run bar for discovered/configured project actions.
        if !self.project.demo && !self.project_actions.is_empty() {
            let mut action_row = div().flex().flex_wrap().items_center().gap_2();
            for (index, action) in self.project_actions.iter().enumerate() {
                let action_clone = action.clone();
                action_row = action_row.child(ui::button(
                    SharedString::from(format!("jobs-action-{index}")),
                    Variant::Outline,
                    Some(Icon::Play),
                    action.name.clone(),
                    cx.listener(move |ws, _, _, cx| ws.run_project_action(action_clone.clone(), cx)),
                ));
            }
            page = page.child(
                ui::card()
                    .rounded(px(10.))
                    .p_3()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(theme::foreground()))
                                    .child("Run project action"),
                            )
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .text_color(rgb(theme::muted_foreground()))
                                    .child("Customize in .zest/actions.toml"),
                            ),
                    )
                    .child(action_row),
            );
        }

        let jobs = self.project.jobs.list(Some(&self.active));
        if jobs.is_empty() {
            return page
                .child(ui::empty_state(
                    Icon::Terminal,
                    "No background jobs for this chat",
                    "Run a project action above or let Zest start a background server/command to watch live logs and stop it here.",
                ))
                .into_any_element();
        }

        let selected_id = self
            .selected_job
            .as_ref()
            .filter(|sel| jobs.iter().any(|j| &j.id == *sel))
            .cloned()
            .unwrap_or_else(|| jobs[0].id.clone());

        let mut list = ui::card()
            .rounded(px(10.))
            .p_2()
            .flex()
            .flex_col()
            .gap(px(2.));
        for (index, job) in jobs.iter().enumerate() {
            let is_selected = job.id == selected_id;
            let job_id_select = job.id.clone();
            let job_id_stop = job.id.clone();
            let running = matches!(job.status, JobStatus::Running);
            let (status_label, status_color) = match job.status {
                JobStatus::Running => ("Running", theme::primary()),
                JobStatus::Stopping => ("Stopping…", theme::WARNING),
                JobStatus::Completed => ("Completed", theme::muted_foreground()),
                JobStatus::Killed => ("Stopped", theme::WARNING),
                JobStatus::Failed => ("Failed", theme::destructive()),
            };
            list = list.child(
                div()
                    .id(SharedString::from(format!("job-row-{index}")))
                    .role(Role::Button)
                    .tab_index(0)
                    .cursor_pointer()
                    .px_2()
                    .py(px(6.))
                    .rounded(px(6.))
                    .flex()
                    .items_center()
                    .gap_2()
                    .when(is_selected, |d| d.bg(alpha(theme::primary(), 0.16)))
                    .hover(|s| s.bg(alpha(theme::secondary(), 0.75)))
                    .on_click(cx.listener(move |ws, _, _, cx| {
                        ws.selected_job = Some(job_id_select.clone());
                        cx.notify();
                    }))
                    .when(running, |d| {
                        d.child(theme::spinner(
                            SharedString::from(format!("job-spin-{index}")),
                            12.,
                        ))
                    })
                    .when(!running, |d| {
                        d.child(
                            theme::icon(Icon::Terminal, 13.)
                                .text_color(rgb(status_color)),
                        )
                    })
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(12.5))
                            .font_weight(if is_selected { FontWeight::SEMIBOLD } else { FontWeight::MEDIUM })
                            .text_color(rgb(theme::foreground()))
                            .child(job.label.clone()),
                    )
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(rgb(theme::muted_foreground()))
                            .child(job.kind.clone()),
                    )
                    .child(
                        div()
                            .text_size(px(11.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(status_color))
                            .child(status_label),
                    )
                    .when(running, |d| {
                        d.child(ui::button(
                            SharedString::from(format!("job-stop-{index}")),
                            Variant::Outline,
                            Some(Icon::Square),
                            "Stop",
                            cx.listener(move |ws, _, _, cx| {
                                ws.stop_job(job_id_stop.clone(), cx);
                            }),
                        ))
                    }),
            );
        }
        page = page.child(list);

        // Live streaming log viewer for the selected job.
        if let Ok(read) = self
            .project
            .jobs
            .read_sync(&selected_id, Some(&self.active), 0)
        {
            const MAX_DISPLAY_LOG_BYTES: usize = 16_384;
            let (display_log, clipped) = if read.text.len() > MAX_DISPLAY_LOG_BYTES {
                let mut start = read.text.len() - MAX_DISPLAY_LOG_BYTES;
                while start < read.text.len() && !read.text.is_char_boundary(start) {
                    start += 1;
                }
                (&read.text[start..], true)
            } else {
                (read.text.as_str(), false)
            };
            let full_log = read.text.clone();
            let log_title = match read.snapshot.detail.as_deref() {
                Some(detail) if !detail.is_empty() => format!("{}  ·  {detail}", read.snapshot.label),
                _ => read.snapshot.label.clone(),
            };
            page = page.child(
                ui::card()
                    .rounded(px(10.))
                    .p_3()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(px(12.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(theme::foreground()))
                                    .child(log_title),
                            )
                            .child(ui::icon_button(
                                "copy-job-logs",
                                Icon::Copy,
                                "Copy job logs",
                                cx.listener(move |ws, _, _, cx| {
                                    cx.write_to_clipboard(ClipboardItem::new_string(full_log.clone()));
                                    ws.toast(ToastKind::Info, "Copied job logs", cx);
                                }),
                            )),
                    )
                    .when(clipped || read.truncated, |d| {
                        d.child(
                            div()
                                .text_size(px(11.))
                                .text_color(rgb(theme::muted_foreground()))
                                .child("Showing latest output tail — use Copy for the full captured buffer."),
                        )
                    })
                    .child(
                        div()
                            .rounded(px(6.))
                            .border_1()
                            .border_color(rgb(theme::border()))
                            .bg(rgb(theme::input_bg()))
                            .p(px(10.))
                            .font_family(MONO)
                            .text_size(px(12.))
                            .line_height(px(18.))
                            .text_color(rgb(theme::secondary_foreground()))
                            .child(if display_log.is_empty() {
                                if matches!(read.snapshot.status, JobStatus::Running) {
                                    "Waiting for output…".to_string()
                                } else {
                                    "(no output)".to_string()
                                }
                            } else {
                                display_log.to_string()
                            }),
                    ),
            );
        }

        page.into_any_element()
    }

    fn browse(&mut self, path: String, folder: bool, cx: &mut Context<Self>) {
        self.report_epoch += 1;
        let epoch = self.report_epoch;
        let root = self.project.path.clone();
        self.entries.clear();
        self.preview = None;
        self.report = "Loading…".into();
        let destination = path.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    if folder {
                        workspace_files::list(&root, Some(&path)).map(|rows| (rows, None))
                    } else {
                        workspace_files::read(&root, &path).map(|file| (vec![], Some(file)))
                    }
                })
                .await;
            let _ = this.update(cx, |ws, cx| {
                if ws.report_epoch != epoch {
                    return;
                }
                match result {
                    Ok((entries, preview)) => {
                        if folder {
                            ws.directory = destination;
                        }
                        ws.entries = entries;
                        ws.preview = preview;
                        ws.report = if folder && ws.entries.is_empty() {
                            "Empty directory".into()
                        } else {
                            String::new()
                        };
                    }
                    Err(e) => ws.report = e,
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Runs the vendor sign-in for one configured provider and polls it until it ends.
    pub(super) fn start_login_for(&mut self, id: String, cx: &mut Context<Self>) {
        use zest_core::{ProviderConfig, auth};
        if self.login.is_some() {
            return;
        }
        let result = match self.project.config.providers.get(&id) {
            Some(ProviderConfig::CodexOAuth { credential, .. }) => auth::start_codex_oauth_login(
                credential
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .unwrap_or(&id),
            ),
            Some(ProviderConfig::CodexCli { .. }) => auth::start_codex_cli_login(),
            Some(ProviderConfig::ClaudeCode { .. }) => auth::start_claude_code_login(),
            _ => return,
        };
        match result {
            Ok(login) => {
                self.toast_pinned(ToastKind::Info, login.spawn.browser_body, cx);
                self.login = Some(login);
            }
            Err(e) => {
                self.toast(ToastKind::Error, e, cx);
                cx.notify();
                return;
            }
        }
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(500))
                    .await;
                let waiting = this.update(cx, |ws, cx| {
                    let Some(login) = ws.login.as_mut() else {
                        return false;
                    };
                    match login.poll_status() {
                        Ok(auth::LoginPoll::Running) => return true,
                        Ok(auth::LoginPoll::Succeeded) => {
                            ws.toast(ToastKind::Success, "Signed in.", cx);
                            ws.load_providers(cx);
                        }
                        Ok(auth::LoginPoll::Failed(detail)) => ws.toast(ToastKind::Error, detail, cx),
                        Err(e) => ws.toast(ToastKind::Error, e.to_string(), cx),
                    }
                    ws.login = None;
                    cx.notify();
                    false
                });
                if !waiting.unwrap_or(false) {
                    break;
                }
            }
        })
        .detach();
        cx.notify();
    }

    fn check_quota(&mut self, cx: &mut Context<Self>) {
        let cfg = self.project.config.clone();
        self.report_epoch += 1;
        let epoch = self.report_epoch;
        self.report = "Checking provider quota…".into();
        let task =
            native::executor().spawn(async move { zest_core::fetch_provider_quotas(&cfg).await });
        cx.spawn(async move |this, cx| {
            let text = match task.await {
                Ok(snapshot) => snapshot
                    .providers
                    .into_iter()
                    .map(|provider| {
                        let mut lines =
                            vec![format!("{}  ·  {}", provider.provider_id, provider.detail)];
                        for b in provider.balances {
                            lines.push(format!("{} {} balance", b.total_balance, b.currency));
                        }
                        for w in provider.windows {
                            lines.push(format!("{}: {:.0}% used", w.label, w.used_percent));
                        }
                        lines.join("\n")
                    })
                    .collect::<Vec<_>>()
                    .join("\n\n"),
                Err(e) => e.to_string(),
            };
            let _ = this.update(cx, |ws, cx| {
                if ws.report_epoch == epoch {
                    ws.report = if text.is_empty() {
                        "No provider quota available.".into()
                    } else {
                        text
                    };
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        if let Some(login) = &mut self.login {
            let _ = login.kill();
        }
    }
}

fn merge_history(
    mut rows: Vec<ThreadSummary>,
    updates: HashMap<String, ThreadSummary>,
) -> Vec<ThreadSummary> {
    rows.retain(|row| !updates.contains_key(&row.id));
    rows.extend(updates.into_values());
    rows.sort_by(history_order);
    rows
}

fn history_order(a: &ThreadSummary, b: &ThreadSummary) -> std::cmp::Ordering {
    b.pinned
        .cmp(&a.pinned)
        .then_with(|| b.updated_at.cmp(&a.updated_at))
        .then_with(|| a.id.cmp(&b.id))
}

fn chat_title(row: &ThreadSummary) -> String {
    row.title.clone().unwrap_or_else(|| "Untitled chat".into())
}

const DELETE_WHILE_RUNNING: &str = "Stop the running turn before deleting this chat.";

pub(super) fn provider_display_name(id: &str, cfg: &zest_core::ProviderConfig) -> String {
    match cfg {
        zest_core::ProviderConfig::ClaudeCode { .. } => "Claude Code".into(),
        zest_core::ProviderConfig::CodexCli { .. } => "Codex CLI".into(),
        zest_core::ProviderConfig::CodexOAuth { .. } => "ChatGPT".into(),
        zest_core::ProviderConfig::Anthropic { .. } => "Anthropic".into(),
        zest_core::ProviderConfig::OpenaiCompatible { .. } => id.into(),
    }
}

/// How a provider reaches its models, for the line under its name in the model picker. Two
/// providers can list the same model: Codex CLI and a ChatGPT account both offer GPT models.
pub(super) fn provider_route(cfg: &zest_core::ProviderConfig) -> &'static str {
    match cfg {
        zest_core::ProviderConfig::ClaudeCode { .. } => {
            "Runs the claude command on this computer, with its sign-in"
        }
        zest_core::ProviderConfig::CodexCli { .. } => {
            "Runs the codex command on this computer, with its sign-in"
        }
        zest_core::ProviderConfig::CodexOAuth { .. } => {
            "Your ChatGPT account, called directly by Zest"
        }
        zest_core::ProviderConfig::Anthropic { .. } => "Your Anthropic API key, called directly",
        zest_core::ProviderConfig::OpenaiCompatible { .. } => "An API key, called directly",
    }
}

#[cfg(test)]
mod history_tests {
    use super::{HashMap, Thread, merge_history};

    #[test]
    fn a_slow_scan_preserves_newer_edits_and_sorts_pinned_chats_first() {
        let mut a = Thread::new().summary();
        a.updated_at = 10;
        let mut b = Thread::new().summary();
        b.updated_at = 20;
        let mut pin = a.clone();
        pin.pinned = true;
        pin.title = Some("edited during scan".into());
        let mut c = Thread::new().summary();
        c.updated_at = 30;
        let rows = merge_history(
            vec![b.clone(), a.clone()],
            HashMap::from([(pin.id.clone(), pin), (c.id.clone(), c.clone())]),
        );
        assert_eq!(
            rows.iter().map(|r| &r.id).collect::<Vec<_>>(),
            [&a.id, &c.id, &b.id]
        );
        assert_eq!(rows[0].title.as_deref(), Some("edited during scan"));
    }
}
fn mark(s: &str, selected: bool) -> String {
    if selected {
        format!("✓ {s}")
    } else {
        s.into()
    }
}

fn format_tokens(n: u64) -> String {
    if n >= 10_000 {
        format!("{}K", n / 1000)
    } else if n >= 1_000 {
        format!("{:.1}K", n as f64 / 1000.0)
    } else {
        n.to_string()
    }
}

impl Workspace {
    fn toggle_popover(&mut self, next: ComposerPopover, cx: &mut Context<Self>) {
        let tag = next.tag();
        if self.popover.as_ref().is_some_and(|p| p.tag() == tag) {
            self.popover = None;
            self.popover_dismissed = None;
        } else if self
            .popover_dismissed
            .take()
            .is_some_and(|(at, prev)| prev == tag && at.elapsed() < std::time::Duration::from_millis(250))
        {
            self.popover = None;
        } else {
            self.popover = Some(next);
        }
        cx.notify();
    }

    /// Floating anchored popovers for composer controls: Model/Provider, Approval Mode,
    /// and Context Usage.
    fn composer_popover_overlay(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let kind = self.popover.as_ref()?;
        if self.panel != Panel::Chat {
            return None;
        }
        let positioned: AnyElement = match kind {
            ComposerPopover::Model(maybe_anchor) => {
                let menu = self.render_model_popover(cx);
                // Open on the chip as it is drawn now, which a resized window may have moved.
                let chip = self.chats[&self.active].read(cx).model_chip.get();
                let anchor = chip
                    .map(|b| point(b.left(), b.top() - px(6.)))
                    .or(maybe_anchor.map(|a| point(a.x - px(24.), a.y - px(20.))));
                match anchor {
                    Some(anchor) => anchored()
                        .anchor(Anchor::BottomLeft)
                        .position(anchor)
                        .snap_to_window_with_margin(px(12.))
                        .child(menu)
                        .into_any_element(),
                    None => div()
                        .size_full()
                        .flex()
                        .items_end()
                        .justify_center()
                        .pb(px(108.))
                        .child(menu)
                        .into_any_element(),
                }
            }
            ComposerPopover::Mode(anchor) => anchored()
                .anchor(Anchor::BottomRight)
                .position(point(anchor.x + px(16.), anchor.y - px(18.)))
                .snap_to_window_with_margin(px(12.))
                .child(self.render_mode_popover(cx))
                .into_any_element(),
            ComposerPopover::Context(anchor) => anchored()
                .anchor(Anchor::BottomRight)
                .position(point(anchor.x + px(16.), anchor.y - px(18.)))
                .snap_to_window_with_margin(px(12.))
                .child(self.render_context_popover(cx))
                .into_any_element(),
            ComposerPopover::ChatMenu(anchor) => anchored()
                .anchor(Anchor::TopRight)
                .position(point(anchor.x + px(14.), anchor.y + px(18.)))
                .snap_to_window_with_margin(px(12.))
                .child(self.render_chat_menu_popover(cx))
                .into_any_element(),
        };

        let backdrop_tag = kind.tag();
        Some(
            div()
                .id("composer-popover-backdrop")
                .absolute()
                .inset_0()
                .occlude()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |ws, _, w, cx| {
                        if backdrop_tag == "model" {
                            ws.close_model_picker(w, cx);
                        }
                        ws.popover = None;
                        ws.popover_dismissed = Some((std::time::Instant::now(), backdrop_tag));
                        ws.delete_confirm = None;
                        cx.stop_propagation();
                        cx.notify();
                    }),
                )
                .child(positioned)
                .into_any_element(),
        )
    }

    fn render_chat_menu_popover(&self, cx: &mut Context<Self>) -> AnyElement {
        use crate::theme::{self, Icon, alpha};
        let chat = self.chat(cx);
        let pinned = chat.thread.lock().unwrap().pinned;
        let confirming_delete = self.delete_confirm.as_deref() == Some(self.active.as_str());
        let active_id = self.active.clone();

        let item = |id: &'static str,
                    glyph: Icon,
                    label: &'static str,
                    destructive: bool,
                    click: Box<dyn Fn(&ClickEvent, &mut Window, &mut App)>| {
            let color = if destructive {
                theme::destructive()
            } else {
                theme::foreground()
            };
            div()
                .id(id)
                .role(Role::Button)
                .aria_label(label)
                .tab_index(0)
                .cursor_pointer()
                .h(px(30.))
                .px(px(10.))
                .rounded(px(6.))
                .flex()
                .items_center()
                .gap(px(8.))
                .text_size(px(12.5))
                .text_color(rgb(color))
                .hover(move |s| {
                    s.bg(if destructive {
                        alpha(theme::destructive(), 0.14)
                    } else {
                        rgb(theme::secondary()).into()
                    })
                })
                .child(theme::icon(glyph, 14.).text_color(rgb(if destructive {
                    theme::destructive()
                } else {
                    theme::muted_foreground()
                })))
                .child(label)
                .on_click(move |ev, w, cx| click(ev, w, cx))
        };

        let mut panel = div()
            .id("chat-menu-popover")
            .w(px(200.))
            .rounded(px(10.))
            .bg(rgb(theme::popover()))
            .border_1()
            .border_color(rgb(theme::border()))
            .shadow_lg()
            .p_1()
            .flex()
            .flex_col()
            .gap(px(2.))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(item(
                "pin",
                if pinned { Icon::PinOff } else { Icon::Pin },
                if pinned { "Unpin chat" } else { "Pin chat" },
                false,
                Box::new(cx.listener(move |ws, _, _, cx| {
                    ws.popover = None;
                    let id = ws.active.clone();
                    ws.set_chat_pinned(&id, !pinned, cx);
                })),
            ))
            .child(item(
                "rename",
                Icon::Pencil,
                "Rename chat",
                false,
                Box::new(cx.listener(|ws, _, w, cx| {
                    ws.popover = None;
                    ws.page(Panel::Rename, w, cx);
                })),
            ))
            .child(item(
                "fork",
                Icon::GitFork,
                "Fork chat",
                false,
                Box::new(cx.listener(|ws, _, w, cx| {
                    ws.popover = None;
                    ws.fork(None, w, cx);
                })),
            ))
            .child(div().my_1().h(px(1.)).bg(alpha(theme::border(), 0.6)));

        if confirming_delete {
            panel = panel.child(
                div()
                    .p_1()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .px_1()
                            .text_size(px(11.5))
                            .text_color(rgb(theme::muted_foreground()))
                            .child("Delete this chat and its saved history?"),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .child(ui::button(
                                "delete-chat-yes",
                                ui::Variant::Destructive,
                                Some(Icon::Trash2),
                                "Delete",
                                cx.listener(move |ws, _, w, cx| {
                                    ws.popover = None;
                                    ws.delete_chat(&active_id, w, cx);
                                }),
                            ))
                            .child(ui::button(
                                "delete-chat-no",
                                ui::Variant::Ghost,
                                None,
                                "Cancel",
                                cx.listener(|ws, _, _, cx| {
                                    ws.delete_confirm = None;
                                    cx.notify();
                                }),
                            )),
                    ),
            );
        } else {
            panel = panel.child(item(
                "delete-chat",
                Icon::Trash2,
                "Delete chat",
                true,
                Box::new(cx.listener(|ws, _, _, cx| {
                    ws.delete_confirm = Some(ws.active.clone());
                    cx.notify();
                })),
            ));
        }

        panel.into_any_element()
    }

    fn render_mode_popover(&self, cx: &mut Context<Self>) -> AnyElement {
        use crate::theme::{self, Icon, alpha};
        let chat = self.chat(cx);
        let current = chat.policy.lock().unwrap().mode();
        let modes: &[(ApprovalMode, &str, &str)] = &[
            (
                ApprovalMode::Manual,
                "Ask",
                "Ask before writing files or running commands.",
            ),
            (
                ApprovalMode::Plan,
                "Plan",
                "Read-only planning without writing files.",
            ),
            (
                ApprovalMode::AcceptEdits,
                "Accept edits",
                "Auto-approve file edits; ask before commands.",
            ),
            (
                ApprovalMode::Auto,
                "Auto",
                "Approve routine workspace actions automatically.",
            ),
            (
                ApprovalMode::Bypass,
                "Bypass",
                "Skip approval prompts for this chat.",
            ),
        ];

        let mut panel = div()
            .id("mode-menu-popover")
            .w(px(270.))
            .rounded(px(10.))
            .bg(rgb(theme::popover()))
            .border_1()
            .border_color(rgb(theme::border()))
            .shadow_lg()
            .p_1()
            .flex()
            .flex_col()
            .gap(px(2.))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                div()
                    .px_2()
                    .py(px(4.))
                    .text_size(px(10.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(rgb(theme::muted_foreground()))
                    .child("MODE"),
            );

        for (index, &(mode, label, hint)) in modes.iter().enumerate() {
            let active = mode == current;
            let is_bypass = mode == ApprovalMode::Bypass;
            panel = panel.child(
                div()
                    .id(SharedString::from(format!("mode-opt-{index}")))
                    .role(Role::Button)
                    // Named so screen readers and gpui-control can pick a mode.
                    .aria_label(format!("{label} mode"))
                    .aria_description(hint)
                    .tab_index(0)
                    .cursor_pointer()
                    .px_2()
                    .py(px(6.))
                    .rounded(px(6.))
                    .when(active, |d| d.bg(rgb(theme::secondary())))
                    .hover(|s| s.bg(alpha(theme::secondary(), 0.8)))
                    .flex()
                    .items_start()
                    .gap_2()
                    .on_click(cx.listener(move |ws, _, _, cx| {
                        ws.chat(cx).policy.lock().unwrap().set_mode(mode);
                        ws.popover = None;
                        cx.notify();
                    }))
                    .child(
                        div()
                            .mt(px(2.))
                            .size(px(14.))
                            .flex()
                            .flex_none()
                            .items_center()
                            .justify_center()
                            .when(active, |d| {
                                d.child(
                                    theme::icon(Icon::Check, 12.)
                                        .text_color(rgb(theme::foreground())),
                                )
                            }),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .font_weight(if active {
                                        FontWeight::SEMIBOLD
                                    } else {
                                        FontWeight::MEDIUM
                                    })
                                    .text_color(rgb(if is_bypass {
                                        theme::destructive()
                                    } else {
                                        theme::foreground()
                                    }))
                                    .child(label),
                            )
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .text_color(rgb(theme::muted_foreground()))
                                    .child(hint),
                            ),
                    ),
            );
        }

        panel.into_any_element()
    }

    fn render_context_popover(&self, cx: &mut Context<Self>) -> AnyElement {
        use crate::theme::{self, Icon};
        let chat = self.chat(cx);
        let busy = self.chats[&self.active].read(cx).turn_active;
        let usage = chat.current_context_usage();

        let mut panel = div()
            .id("context-menu-popover")
            .w(px(290.))
            .rounded(px(10.))
            .bg(rgb(theme::popover()))
            .border_1()
            .border_color(rgb(theme::border()))
            .shadow_lg()
            .p_3()
            .flex()
            .flex_col()
            .gap_2()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());

        let Some(u) = usage else {
            return panel
                .child(
                    div()
                        .text_size(px(12.))
                        .text_color(rgb(theme::muted_foreground()))
                        .child("Context usage unavailable for this provider."),
                )
                .into_any_element();
        };

        let pct = u.percent_full.round() as u64;
        let stat_row = |label: &'static str, value: String| {
            div()
                .flex()
                .items_center()
                .justify_between()
                .text_size(px(11.))
                .child(
                    div()
                        .text_color(rgb(theme::muted_foreground()))
                        .child(label),
                )
                .child(
                    div()
                        .font_family(MONO)
                        .text_color(rgb(theme::foreground()))
                        .child(value),
                )
        };

        panel = panel
            .child(
                div()
                    .flex()
                    .items_start()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .text_size(px(13.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child("Context usage"),
                            )
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .text_color(rgb(theme::muted_foreground()))
                                    .child(format!(
                                        "{pct}% full · ~{} / {}",
                                        format_tokens(u.used_tokens),
                                        format_tokens(u.window_tokens)
                                    )),
                            ),
                    )
                    .child(crate::ui::icon_button_xs(
                        "close-context-popover",
                        Icon::X,
                        "Close",
                        cx.listener(|ws, _, _, cx| {
                            ws.popover = None;
                            cx.notify();
                        }),
                    )),
            )
            .child(
                div()
                    .text_size(px(11.))
                    .text_color(rgb(theme::muted_foreground()))
                    .child(if u.source == "last_turn" {
                        "Based on the latest response."
                    } else {
                        "Estimated from the conversation."
                    }),
            )
            .child(
                div()
                    .text_size(px(11.))
                    .text_color(rgb(if u.should_auto_compact {
                        theme::primary()
                    } else {
                        theme::muted_foreground()
                    }))
                    .child(if u.should_auto_compact {
                        "This conversation will be compacted automatically after this turn.".to_string()
                    } else {
                        format!(
                            "Automatic compaction starts at {}% full.",
                            u.auto_compact_threshold_percent
                        )
                    }),
            )
            .child(
                div()
                    .pt_2()
                    .border_t_1()
                    .border_color(theme::alpha(theme::border(), 0.6))
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .child(stat_row("System", format_tokens(u.system_tokens)))
                    .child(stat_row("Conversation", format_tokens(u.conversation_tokens)))
                    .child(stat_row("Tool schemas", format_tokens(u.tool_schema_tokens)))
                    .child(stat_row("Messages", u.message_count.to_string()))
                    .child(stat_row("Checkpoints", u.checkpoint_count.to_string())),
            );

        if u.source == "last_turn" {
            panel = panel.child(
                div()
                    .pt_2()
                    .border_t_1()
                    .border_color(theme::alpha(theme::border(), 0.6))
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .child(stat_row("Fresh input", format_tokens(u.input_tokens)))
                    .child(stat_row("From cache", format_tokens(u.cache_read_tokens)))
                    .child(stat_row("Cache write", format_tokens(u.cache_write_tokens))),
            );
        }

        if u.checkpoint_count > 0 {
            panel = panel.child(
                div()
                    .pt_2()
                    .border_t_1()
                    .border_color(theme::alpha(theme::border(), 0.6))
                    .flex()
                    .items_center()
                    .gap(px(5.))
                    .text_size(px(10.5))
                    .text_color(rgb(theme::muted_foreground()))
                    .child(theme::icon(Icon::CircleCheck, 12.).text_color(rgb(theme::primary())))
                    .child("A restore point is available for this conversation."),
            );
        }

        if u.can_compact && !busy {
            panel = panel.child(
                div().pt_1().child(
                    crate::ui::button(
                        "compact-now",
                        crate::ui::Variant::Outline,
                        None,
                        "Compact conversation",
                        cx.listener(|ws, _, _, cx| {
                            ws.popover = None;
                            if let Some(root) = ws.chats.get(&ws.active).cloned() {
                                root.update(cx, |r, cx| r.trigger_compact(cx));
                            }
                            cx.notify();
                        }),
                    )
                    .w_full()
                    .justify_center(),
                ),
            );
        }

        panel.into_any_element()
    }
}

impl Render for Workspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.track_navigation();
        self.hide_other_browsers(cx);
        self.sync_address(window, cx);
        let main = if self.panel == Panel::Chat {
            let chat = chrome::canvas_frame(self.panes(cx), self.surfaces().canvas);
            match self.dock {
                Some(tool) => {
                    // Keep the panel inside a window that got smaller since it was sized.
                    let sidebar = if self.sidebar_open { crate::theme::SIDEBAR_WIDTH } else { 44. };
                    let row = f32::from(window.viewport_size().width) - sidebar;
                    self.dock_width = dock::clamp_dock(self.dock_width, row);
                    self.with_dock(chat, tool, cx)
                }
                None => chat.into_any_element(),
            }
        } else {
            self.page_frame(self.panel_body(cx), cx)
        };
        let toasts = self.toast_stack(cx);
        let backdrop = self.wallpaper.backdrop();
        div()
            .id("workspace")
            .key_context("Workspace")
            .track_focus(&self.focus)
            .size_full()
            .flex()
            .on_action(cx.listener(|ws, _: &NewChat, w, cx| ws.new_chat(w, cx)))
            .on_action(cx.listener(|ws, _: &FindChat, w, cx| ws.toggle_palette(w, cx)))
            .on_action(cx.listener(|ws, _: &OpenFolder, w, cx| ws.pick_project(w, cx)))
            .on_action(cx.listener(|ws, _: &ZoomPane, _, cx| ws.zoom_active(cx)))
            .on_action(cx.listener(|ws, _: &MinimizePane, w, cx| ws.minimize_active(w, cx)))
            .on_action(cx.listener(|ws, _: &ToggleSplit, w, cx| ws.split(w, cx)))
            .on_action(cx.listener(|ws, _: &ToggleWorkbench, w, cx| ws.toggle_dock(w, cx)))
            .on_action(cx.listener(|ws, _: &ClosePanel, w, cx| {
                if ws.row_delete.take().is_some() {
                    cx.notify();
                } else if ws.popover.is_some() {
                    ws.popover = None;
                    cx.notify();
                } else if ws.panel != Panel::Chat {
                    ws.page(Panel::Chat, w, cx);
                }
            }))
            .bg(rgb(if backdrop.is_some() { crate::theme::background() } else { crate::theme::header() }))
            .font_family(sans())
            .text_color(rgb(fg()))
            .text_size(px(14.))
            .relative()
            // The sidebar is left as it is without a wallpaper; the photo sits behind the chat side.
            .child(crate::theme::without_wallpaper(|| self.sidebar(cx)))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .relative()
                    .when_some(self.wallpaper.image.clone().zip(backdrop), |d, (image, backdrop)| {
                        d.child(img(image).absolute().inset_0().size_full().object_fit(ObjectFit::Cover)).child(
                            div()
                                .absolute()
                                .inset_0()
                                .bg(crate::theme::alpha(crate::theme::background(), backdrop.scrim)),
                        )
                    })
                    .child(self.header(cx))
                    .child(main),
            )
            .children(toasts)
            .children(self.composer_popover_overlay(cx))
            .children(self.palette_overlay(cx))
            .children(self.delete_chat_dialog(cx))
    }
}

/// Opens a local file (optionally at a 1-based line) or folder in the user's editor
/// (`ZEST_EDITOR`, `VISUAL`, `EDITOR`, VS Code, or Cursor) with an OS-default fallback.
fn open_path_in_editor(path: &std::path::Path, line: Option<usize>) -> Result<(), String> {
    fn find_in_path(names: &[&str]) -> Option<PathBuf> {
        let path_env = std::env::var_os("PATH")?;
        for dir in std::env::split_paths(&path_env) {
            for name in names {
                let candidate = dir.join(name);
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
        None
    }

    let is_file = path.is_file();
    let target_with_line = match line.filter(|_| is_file) {
        Some(n) => format!("{}:{n}", path.display()),
        None => path.display().to_string(),
    };

    // 1. Explicit editor override via env var.
    for var in ["ZEST_EDITOR", "VISUAL", "EDITOR"] {
        if let Ok(editor) = std::env::var(var) {
            let editor = editor.trim();
            if !editor.is_empty() {
                let lower = editor.to_ascii_lowercase();
                let mut cmd = std::process::Command::new(editor);
                if (lower.contains("code") || lower.contains("cursor")) && line.is_some() && is_file {
                    cmd.args(["-g", &target_with_line]);
                } else {
                    cmd.arg(path);
                }
                #[cfg(windows)]
                {
                    use std::os::windows::process::CommandExt;
                    cmd.creation_flags(0x0800_0000);
                }
                if cmd.spawn().is_ok() {
                    return Ok(());
                }
            }
        }
    }

    // 2. VS Code or Cursor on PATH.
    #[cfg(windows)]
    let candidates: &[&str] = &["code.cmd", "code.exe", "cursor.cmd", "cursor.exe"];
    #[cfg(not(windows))]
    let candidates: &[&str] = &["code", "cursor"];

    if let Some(bin) = find_in_path(candidates) {
        let mut cmd = std::process::Command::new(&bin);
        if line.is_some() && is_file {
            cmd.args(["-g", &target_with_line]);
        } else {
            cmd.arg(path);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000);
        }
        if cmd.spawn().is_ok() {
            return Ok(());
        }
    }

    // 3. OS-default handler fallback.
    #[cfg(windows)]
    let spawn = {
        use std::os::windows::process::CommandExt;
        std::process::Command::new("cmd")
            .args(["/C", "start", "", &path.display().to_string()])
            .creation_flags(0x0800_0000)
            .spawn()
    };
    #[cfg(target_os = "macos")]
    let spawn = std::process::Command::new("open").arg(path).spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let spawn = std::process::Command::new("xdg-open").arg(path).spawn();

    spawn
        .map(|_| ())
        .map_err(|e| format!("Could not open {}: {e}", path.display()))
}

/// Set by `--no-focus`: windows open without taking focus from the app the user is in.
static NO_FOCUS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn no_focus() -> bool {
    NO_FOCUS.load(std::sync::atomic::Ordering::Relaxed)
}

fn open_window(path: PathBuf, demo: bool, test: bool, cx: &mut App) -> Result<(), String> {
    let project = Project::open(path, demo).map_err(|e| e.to_string())?;
    if !demo && !test {
        launcher::record_recent_project(&project.registry_dir, &project.path);
    }
    open_project_window(project, test, cx).map(|_| ())
}

fn open_project_window(
    project: Project,
    test: bool,
    cx: &mut App,
) -> Result<WindowHandle<Workspace>, String> {
    for existing in cx.windows() {
        if let Some(handle) = existing.downcast::<Workspace>() {
            if handle
                .update(cx, |ws, window, cx| {
                    if ws.project.path != project.path {
                        return false;
                    }
                    // activate_window presses Alt in whatever app has the keyboard.
                    if !no_focus() {
                        window.activate_window();
                        cx.activate(true);
                    }
                    true
                })
                .unwrap_or(false)
            {
                return Ok(handle);
            }
        }
    }
    let bounds = Bounds::centered(None, size(px(1150.), px(790.)), cx);
    let window = cx
        .open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                focus: !test && !no_focus(),
                titlebar: Some(TitlebarOptions {
                    title: Some("Zest".into()),
                    ..Default::default()
                }),
                ..Default::default()
            },
            |w, cx| {
                // Before the first frame, so the window never shows on top of the user's.
                if no_focus() {
                    no_focus::keep_in_background(w);
                }
                cx.new(|cx| Workspace::new(project, w, cx))
            },
        )
        .map_err(|e| e.to_string())?;
    if test {
        cx.spawn(async move |cx| {
            workspace_test::check(window, cx).await;
        })
        .detach();
    }
    Ok(window)
}

fn launch_picker(cx: &mut App) -> Result<(), String> {
    launcher::launch_picker(cx)
}

pub fn launch_if_requested() -> bool {
    let mut args = std::env::args_os().skip(1);
    let mut path = None;
    let mut demo = false;
    let mut test = false;
    while let Some(arg) = args.next() {
        if arg == "--launcher" {
            continue;
        } else if arg == "--project" {
            path = Some(PathBuf::from(args.next().unwrap_or_else(|| {
                eprintln!("--project needs a directory");
                std::process::exit(2)
            })));
        } else if arg == "--demo" {
            demo = true;
        } else if arg == "--no-focus" {
            NO_FOCUS.store(true, std::sync::atomic::Ordering::Relaxed);
        } else if arg == "--selftest-workspace" {
            demo = true;
            test = true;
        } else if arg == "--help" || arg == "-h" {
            println!(
                "Zest native workspace\n  --project DIRECTORY    Open a project (default: choose a folder)\n  --demo                 Open a temporary offline project\n  --no-focus             Open without taking focus (for automation)\n  --selftest-workspace   Exercise the native workspace offline\n  --selftest-queue       Exercise the original stream fixture"
            );
            return true;
        } else if arg.to_str().is_some_and(|s| {
            matches!(
                s.split('=').next().unwrap_or(""),
                "--agent"
                    | "--bench"
                    | "--scroll"
                    | "--idle"
                    | "--selftest"
                    | "--selftest-queue"
                    | "--webview"
                    | "--history"
                    | "--rate"
                    | "--secs"
                    | "--langs"
                    | "--open"
                    | "--focus"
                    | "--topmost"
                    | "--show"
                    | "--a11y"
            )
        }) && path.is_none()
            && !demo
        {
            return false;
        } else {
            eprintln!(
                "Unknown or incompatible workspace option: {}",
                arg.to_string_lossy()
            );
            std::process::exit(2);
        }
    }
    let temp = demo.then(|| tempfile::tempdir().expect("demo workspace"));
    let root = temp.as_ref().map(|d| d.path().to_owned()).or(path);
    if !demo {
        zest_core::load_env();
        if let Err(e) = zest_core::ensure_user_config() {
            eprintln!("Could not initialize provider configuration: {e}");
        }
    }
    if test {
        workspace_test::init_repository(root.as_deref().expect("temporary test directory"));
    }
    // Usage days and streaks are bucketed by local date.
    zest_core::usage::set_local_offset_minutes(chrono::Local::now().offset().local_minus_utc() / 60);
    crate::theme::application().run(move |cx| {
        crate::theme::load_fonts(cx);
        // The installers tag their shortcuts with this ID (packaging/gpui/windows),
        // so the taskbar groups these windows with them. Change both together.
        cx.set_app_identity("dev.zest.app", "Zest");
        cx.on_system_notification_response(|response, cx| {
            let Some((owner, chat)) = response.tag.split_once('/') else {
                return;
            };
            for window in cx.windows() {
                if let Some(handle) = window.downcast::<Workspace>() {
                    let opened = handle
                        .update(cx, |ws, w, cx| {
                            if owner != cx.entity_id().as_u64().to_string()
                                || !ws.chats.contains_key(chat)
                            {
                                return false;
                            }
                            ws.open(chat, w, cx);
                            w.activate_window();
                            cx.activate(true);
                            true
                        })
                        .unwrap_or(false);
                    if opened {
                        break;
                    }
                }
            }
        });
        composer::bind_keys(cx);
        review::bind_keys(cx);
        cx.bind_keys([
            KeyBinding::new("ctrl-n", NewChat, Some("Workspace")),
            KeyBinding::new("ctrl-k", FindChat, Some("Workspace")),
            KeyBinding::new("ctrl-shift-enter", ZoomPane, Some("Workspace")),
            KeyBinding::new("ctrl-shift-h", MinimizePane, Some("Workspace")),
            KeyBinding::new("ctrl-o", OpenFolder, Some("Workspace")),
            KeyBinding::new("ctrl-\\", ToggleSplit, Some("Workspace")),
            KeyBinding::new("ctrl-alt-b", ToggleWorkbench, Some("Workspace")),
            KeyBinding::new("escape", ClosePanel, Some("Workspace")),
        ]);
        let root = root.or_else(|| (!demo).then(launcher::auto_resume_project).flatten());
        let result = match root {
            Some(path) => open_window(path, demo, test, cx),
            None => launch_picker(cx),
        };
        if let Err(e) = result {
            eprintln!("Could not open project: {e}");
            std::process::exit(1);
        }
        // On macOS this brings the app forward; on Windows it does nothing.
        if !test && !no_focus() {
            cx.activate(true);
        }
    });
    drop(temp);
    true
}

/// Replaces a field's text and puts the caret at its end.
fn set_field(field: &Entity<Composer>, text: &str, cx: &mut App) {
    field.update(cx, |c, cx| {
        c.text = text.to_string();
        c.sel = c.text.len()..c.text.len();
        c.reversed = false;
        c.marked = None;
        cx.notify();
    });
}
