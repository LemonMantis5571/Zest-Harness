use super::*;
use crate::plugins;
use zest_plugin_api::NOW_PLAYING_ID;

#[derive(Default)]
pub(super) struct Extras {
    rows: Vec<plugins::PluginView>,
    media: Option<plugins::NowPlayingView>,
    busy: bool,
    poll: Option<Task<()>>,
}

enum Action {
    Refresh,
    Enable(String, bool),
    Play(&'static str),
    Volume(f64),
}

enum Update {
    List(Vec<plugins::PluginView>, Option<plugins::NowPlayingView>),
    Media(plugins::NowPlayingView),
}

impl Action {
    fn run(self) -> Result<Update, String> {
        match self {
            Self::Refresh | Self::Enable(..) => {
                let rows = if let Self::Enable(id, enabled) = self {
                    plugins::set_enabled(&id, enabled)?
                } else {
                    plugins::list()
                };
                let enabled = |id| rows.iter().any(|r| r.id == id && r.enabled);
                let media = enabled(NOW_PLAYING_ID).then(plugins::now_playing);
                Ok(Update::List(rows, media))
            }
            Self::Play(action) => plugins::control(action).map(Update::Media),
            Self::Volume(value) => plugins::set_volume(value).map(Update::Media),
        }
    }
}

impl Extras {
    pub(super) fn track_label(&self) -> Option<String> {
        self.media
            .as_ref()
            .map(|m| m.title.clone().unwrap_or_else(|| "Now Playing".into()))
    }
}

impl Workspace {
    pub(super) fn load_extras(&mut self, cx: &mut Context<Self>) {
        self.apply_extra(Action::Refresh, cx);
    }

    fn apply_extra(&mut self, action: Action, cx: &mut Context<Self>) {
        if self.project.demo || self.extras.busy {
            return;
        }
        self.extras.busy = true;
        self.extras.poll = None;
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { action.run() })
                .await;
            let _ = this.update(cx, |ws, cx| {
                ws.extras.busy = false;
                match result {
                    Ok(Update::List(rows, media)) => {
                        ws.extras.rows = rows;
                        ws.extras.media = media;
                    }
                    Ok(Update::Media(media)) => ws.extras.media = Some(media),
                    Err(error) => ws.toast(ToastKind::Error, error, cx),
                }
                if ws.extras.media.is_some() {
                    ws.poll_music(cx);
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn poll_music(&mut self, cx: &mut Context<Self>) {
        self.extras.poll = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(5)).await;
                let media = cx
                    .background_executor()
                    .spawn(async { plugins::now_playing() })
                    .await;
                let keep = this
                    .update(cx, |ws, cx| {
                        if media.status == "disabled" {
                            ws.extras.media = None;
                        } else {
                            ws.extras.media = Some(media);
                        }
                        cx.notify();
                        ws.extras.media.is_some()
                    })
                    .unwrap_or(false);
                if !keep {
                    break;
                }
            }
        }));
    }

    pub(super) fn extras_body(&self, cx: &mut Context<Self>) -> impl IntoElement {
        use crate::theme::{self, Icon, alpha};
        use crate::ui::{self, Variant};

        let mut body = div().flex().flex_col().gap_4();
        if self.project.demo {
            return body.child(ui::empty_state(
                Icon::Puzzle,
                "Add-ons unavailable in offline demo",
                "Open a project window to turn on optional local integrations like Now Playing.",
            ));
        }
        body = body.child(
            div()
                .flex()
                .items_start()
                .justify_between()
                .gap_3()
                .child(ui::section_heading(
                    "Extras",
                    "Optional local integrations. They stay on this PC, and each one is off until you turn it on.",
                ))
                .child(
                    div()
                        .flex()
                        .flex_none()
                        .items_center()
                        .gap_2()
                        .child(ui::button(
                            "open-plugins",
                            Variant::Secondary,
                            Some(Icon::FolderOpen),
                            "Open folder",
                            cx.listener(|ws, _, _, cx| match plugins::ensure_plugin_folder() {
                                Ok(path) => cx.open_with_system(&path),
                                Err(e) => {
                                    ws.toast(ToastKind::Error, e, cx);
                                    cx.notify();
                                }
                            }),
                        ))
                        .child(ui::button(
                            "refresh-extras",
                            Variant::Outline,
                            Some(if self.extras.busy { Icon::LoaderCircle } else { Icon::RefreshCw }),
                            if self.extras.busy { "Refreshing…" } else { "Refresh" },
                            cx.listener(|ws, _, _, cx| ws.load_extras(cx)),
                        )),
                ),
        );
        if self.extras.busy && self.extras.rows.is_empty() {
            return body.child(ui::loading_row("addons-loading", "Loading add-ons…"));
        }
        if self.extras.rows.is_empty() {
            return body.child(ui::empty_state(
                Icon::Puzzle,
                "No add-ons installed",
                "Open the add-ons folder to place local Zest plugins, then click Refresh.",
            ));
        }

        let mut list = div().flex().flex_col().gap_3();
        for (i, row) in self.extras.rows.iter().enumerate() {
            let id = row.id.clone();
            let enable = !row.enabled;
            let action = if !row.available {
                // The old Wallpaper add-on is not broken: Zest does its job itself now.
                let built_in = row.id == plugins::BUILT_IN_WALLPAPER;
                ui::pill(None, if built_in { "Built in" } else { "Not ready" }).into_any_element()
            } else {
                ui::button(
                    ("plugin-toggle", i),
                    if row.enabled { Variant::Outline } else { Variant::Primary },
                    None,
                    if enable { "Turn on" } else { "Turn off" },
                    cx.listener(move |ws, _, _, cx| {
                        ws.apply_extra(Action::Enable(id.clone(), enable), cx);
                    }),
                )
                .into_any_element()
            };

            let mut card = ui::card()
                .rounded(px(10.))
                .p_3()
                .flex()
                .flex_col()
                .gap_3()
                .child(
                    div()
                        .flex()
                        .items_start()
                        .justify_between()
                        .gap_3()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap(px(3.))
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap_2()
                                        .child(
                                            div()
                                                .text_size(px(13.5))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(rgb(theme::foreground()))
                                                .child(row.name.clone()),
                                        )
                                        .when(row.enabled, |d| d.child(ui::pill(None, "On"))),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.5))
                                        .line_height(px(17.))
                                        .text_color(rgb(theme::muted_foreground()))
                                        .child(row.description.clone()),
                                )
                                .when(row.detail != "Ready" && !row.detail.is_empty(), |d| {
                                    d.child(
                                        div()
                                            .mt(px(2.))
                                            .text_size(px(11.))
                                            .text_color(rgb(theme::muted_foreground()))
                                            .child(row.detail.clone()),
                                    )
                                }),
                        )
                        .child(action),
                );

            if row.id == "now-playing" && row.enabled
                && let Some(media) = &self.extras.media
            {
                let summary = [
                    media.title.as_deref(),
                    media.artist.as_deref(),
                    Some(media.status.as_str()),
                ]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" · ");
                let mut controls = div().flex().flex_wrap().items_center().gap_2();
                for (action_name, label, supported) in [
                    ("previous", "Previous", media.can_previous),
                    ("toggle", "Play / pause", media.can_toggle),
                    ("next", "Next", media.can_next),
                ] {
                    if supported != Some(false) {
                        controls = controls.child(ui::button(
                            action_name,
                            Variant::Outline,
                            None,
                            label,
                            cx.listener(move |ws, _, _, cx| ws.apply_extra(Action::Play(action_name), cx)),
                        ));
                    }
                }
                if let Some(volume) = media.volume_percent {
                    for (label, step) in [("Quieter", -10.), ("Louder", 10.)] {
                        controls = controls.child(ui::button(
                            label,
                            Variant::Ghost,
                            None,
                            label,
                            cx.listener(move |ws, _, _, cx| {
                                ws.apply_extra(Action::Volume(volume + step), cx)
                            }),
                        ));
                    }
                    controls = controls.child(ui::pill(None, format!("Volume {:.0}%", volume)));
                }
                card = card.child(
                    div()
                        .rounded(px(8.))
                        .border_1()
                        .border_color(alpha(theme::border(), 0.7))
                        .bg(alpha(theme::background(), 0.5))
                        .p_3()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(theme::icon(Icon::Music, 14.).text_color(rgb(theme::primary())))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .text_size(px(12.5))
                                        .font_weight(FontWeight::MEDIUM)
                                        .child(if summary.is_empty() { media.detail.clone() } else { summary }),
                                ),
                        )
                        .when(!media.detail.is_empty(), |d| d.child(ui::hint(media.detail.clone())))
                        .child(controls),
                );
            }

            list = list.child(card);
        }

        body.child(list)
    }
}
