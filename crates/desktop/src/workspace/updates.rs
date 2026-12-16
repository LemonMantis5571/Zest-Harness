//! The sidebar row that offers a newer Zest and installs it (`crate::updater`).

use super::*;
use crate::updater::{self, Install, Update};

/// How often an open window asks GitHub again.
const RECHECK: Duration = Duration::from_secs(12 * 60 * 60);

#[derive(Default)]
pub(super) enum UpdateState {
    #[default]
    Current,
    Ready(Update),
    Installing(Update),
}

impl UpdateState {
    /// A check's answer, unless an install is already under way.
    fn found(&mut self, update: Option<Update>) {
        if !matches!(self, Self::Installing(_)) {
            *self = update.map_or(Self::Current, Self::Ready);
        }
    }
}

const RUNNING: &str = "Let the running chat finish, then update.";

impl Workspace {
    /// Checks for a newer release now and every 12 hours while the window is
    /// open. The offline demo stays offline; a failed check stays quiet.
    pub(super) fn watch_updates(&mut self, cx: &mut Context<Self>) {
        if self.project.demo {
            return;
        }
        self.update_watch = Some(cx.spawn(async move |this, cx| {
            loop {
                let task = crate::native::executor().spawn(updater::check());
                if let Ok(Ok(found)) = task.await {
                    let alive = this.update(cx, |ws, cx| {
                        ws.update.found(found);
                        cx.notify();
                    });
                    if alive.is_err() {
                        break;
                    }
                }
                cx.background_executor().timer(RECHECK).await;
            }
        }));
    }

    /// Whether a chat in any Zest window is mid-turn; updating quits them all.
    fn any_turn_running(&self, window: &Window, cx: &App) -> bool {
        let here = window.window_handle().window_id();
        let busy = |ws: &Workspace| ws.chats.keys().any(|id| ws.turn_running(id, cx));
        busy(self)
            || cx
                .windows()
                .into_iter()
                .filter(|other| other.window_id() != here)
                .filter_map(|other| other.downcast::<Workspace>())
                .any(|other| other.read(cx).is_ok_and(busy))
    }

    fn install_update(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let UpdateState::Ready(update) = &self.update else {
            return;
        };
        let update = update.clone();
        if update.install == Install::Other {
            cx.open_url(&update.page);
            return;
        }
        if self.any_turn_running(window, cx) {
            self.toast(ToastKind::Info, RUNNING, cx);
            return;
        }
        self.update = UpdateState::Installing(update.clone());
        cx.notify();
        cx.spawn(async move |this, cx| {
            let task = {
                let update = update.clone();
                crate::native::executor().spawn(async move {
                    let file = updater::download(&update).await?;
                    updater::install(&file, update.install).await
                })
            };
            let result = task.await.map_err(|e| e.to_string()).and_then(|installed| installed);
            let _ = this.update(cx, |ws, cx| match result {
                // The installer, or the restart waiting for this process, takes over.
                Ok(()) => cx.quit(),
                Err(error) => {
                    ws.update = UpdateState::Ready(update);
                    ws.toast(ToastKind::Error, error, cx);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// The row above the account button while a newer release is out.
    pub(super) fn update_row(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        use crate::theme::{self, Icon, alpha};
        let (update, installing) = match &self.update {
            UpdateState::Current => return None,
            UpdateState::Ready(update) => (update, false),
            UpdateState::Installing(update) => (update, true),
        };
        let (detail, action) = match update.install {
            Install::Setup | Install::AppImage => ("Restarts Zest", "Update"),
            Install::Msi => ("Windows asks first", "Update"),
            Install::Deb | Install::Rpm => ("Asks for your password", "Update"),
            Install::Other => ("Download page", "Download"),
        };
        let action = if installing { "Updating…" } else { action };
        Some(
            div()
                .flex_none()
                .mx(px(6.))
                .mb(px(6.))
                .p(px(8.))
                .rounded(px(8.))
                .border_1()
                .border_color(alpha(theme::primary(), 0.35))
                .bg(alpha(theme::primary(), 0.08))
                .flex()
                .items_center()
                .gap_2()
                .child(theme::icon(Icon::Download, 14.).text_color(rgb(theme::primary())))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .truncate()
                                .text_size(px(12.5))
                                .font_weight(FontWeight::MEDIUM)
                                .child(format!("Zest {} is out", update.version)),
                        )
                        .child(
                            div()
                                .truncate()
                                .text_size(px(11.))
                                .text_color(rgb(theme::muted_foreground()))
                                .child(detail),
                        ),
                )
                .child(crate::ui::button(
                    "update-zest",
                    crate::ui::Variant::Primary,
                    installing.then_some(Icon::LoaderCircle),
                    action,
                    cx.listener(|ws, _, window, cx| ws.install_update(window, cx)),
                ))
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::UpdateState;

    #[test]
    fn a_check_never_interrupts_an_install() {
        let mut state = UpdateState::default();
        state.found(None);
        assert!(matches!(state, UpdateState::Current));
        // Built from a plan the updater tests cover; here only the state moves.
        let Some(update) = crate::updater::tests_support::update("0.7.0") else {
            panic!("a test update");
        };
        state.found(Some(update.clone()));
        assert!(matches!(&state, UpdateState::Ready(u) if u.version == "0.7.0"));
        state = UpdateState::Installing(update);
        state.found(None);
        assert!(matches!(state, UpdateState::Installing(_)), "the install keeps going");
    }
}
