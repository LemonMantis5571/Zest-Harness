//! The model picker that opens from the composer's model chip or `/model`: a search field over
//! every configured provider's models, grouped by provider, with the chosen model's
//! capabilities, an effort track, and Reset to default. Up and Down move the highlight, Enter
//! picks it, Escape or a click outside closes the picker.

use super::*;
use std::collections::HashSet;

use crate::composer::{Composer, ComposerEvent};
use crate::theme::{self, Icon, alpha};
use zest_core::provider::{ModelSpec, ProviderDescriptor};

/// One provider as the picker shows it.
pub(crate) struct Group {
    pub(crate) id: String,
    pub(crate) label: String,
    /// How the provider reaches its models, shown under its name.
    pub(crate) route: &'static str,
    /// A vendor CLI runs the agent loop.
    pub(crate) cli: bool,
    pub(crate) default_model: String,
    pub(crate) models: Vec<ModelSpec>,
}

impl Group {
    pub(crate) fn new(
        id: &str,
        label: String,
        route: &'static str,
        cli: bool,
        descriptor: ProviderDescriptor,
    ) -> Self {
        let mut models = descriptor.models;
        // A provider whose catalogue is empty still runs its default model.
        if models.is_empty() {
            models.push(ModelSpec {
                id: descriptor.default_model.clone(),
                efforts: Vec::new(),
                context_window: 0,
                supports_tools: true,
                supports_vision: false,
                resolves_to: None,
                needs_cli: None,
            });
        }
        Self {
            id: id.to_owned(),
            label,
            route,
            cli,
            default_model: descriptor.default_model,
            models,
        }
    }
}

/// The model ids more than one provider lists. Their rows name their provider, because a
/// heading scrolled out of sight no longer says which one a row belongs to.
pub(crate) fn shared_models(groups: &[Group]) -> HashSet<&str> {
    let mut seen = HashSet::new();
    let mut shared = HashSet::new();
    for group in groups {
        let ids: HashSet<&str> = group.models.iter().map(|m| m.id.as_str()).collect();
        for id in ids {
            if !seen.insert(id) {
                shared.insert(id);
            }
        }
    }
    shared
}

/// A listed model: `(group, model)` indexes into the groups it was found in.
pub(crate) type Row = (usize, usize);

/// The models that match `query`, in provider order and then catalogue order. Every word of
/// the query must appear in the provider's name or id, the model's id, or the model it runs as,
/// so "anthropic opus" and "sonnet 5" both narrow the list.
pub(crate) fn rows(query: &str, groups: &[Group]) -> Vec<Row> {
    let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
    let mut found = Vec::new();
    for (g, group) in groups.iter().enumerate() {
        for (m, spec) in group.models.iter().enumerate() {
            let text = format!(
                "{} {} {} {}",
                group.label,
                group.id,
                spec.id,
                spec.resolves_to.as_deref().unwrap_or_default()
            )
            .to_lowercase();
            if words.iter().all(|word| text.contains(word.as_str())) {
                found.push((g, m));
            }
        }
    }
    found
}

/// The row to highlight first: the chat's current model when it is listed, else the first.
pub(crate) fn initial_highlight(
    rows: &[Row],
    groups: &[Group],
    provider: &str,
    model: &str,
) -> usize {
    rows.iter()
        .position(|&(g, m)| groups[g].id == provider && groups[g].models[m].id == model)
        .unwrap_or(0)
}

/// Moves the highlight by `step`, wrapping at both ends.
pub(crate) fn step(highlight: usize, step: i32, count: usize) -> usize {
    if count == 0 {
        return 0;
    }
    (highlight as i64 + step as i64).rem_euclid(count as i64) as usize
}

/// The position of row `index` among the list's children, which put a heading before each
/// provider's first row.
pub(crate) fn child_index(rows: &[Row], index: usize) -> usize {
    let headings = rows[..=index.min(rows.len().saturating_sub(1))]
        .iter()
        .enumerate()
        .filter(|(i, (g, _))| *i == 0 || rows[i - 1].0 != *g)
        .count();
    index + headings
}

/// A context window in tokens, as "200K" or "1M".
fn context_size(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        let millions = tokens as f64 / 1_000_000.0;
        if millions.fract() == 0.0 {
            format!("{millions:.0}M")
        } else {
            format!("{millions:.1}M")
        }
    } else {
        format_tokens(tokens)
    }
}

/// Gives providers that share a name their id as well, as "Anthropic (work)", so every row
/// says which one it belongs to.
pub(crate) fn disambiguate(groups: &mut [Group]) {
    let labels: Vec<String> = groups.iter().map(|g| g.label.clone()).collect();
    for group in groups.iter_mut() {
        if labels.iter().filter(|l| **l == group.label).count() > 1
            && !group.label.eq_ignore_ascii_case(&group.id)
        {
            group.label = format!("{} ({})", group.label, group.id);
        }
    }
}

/// What a model can do, for the line under the picker's header.
pub(crate) fn capabilities(spec: &ModelSpec) -> String {
    let mut parts = Vec::new();
    if spec.context_window > 0 {
        parts.push(format!("{} context", context_size(spec.context_window)));
    }
    parts.push(
        if spec.supports_tools {
            "Tools"
        } else {
            "Text only"
        }
        .to_owned(),
    );
    if spec.supports_vision {
        parts.push("Vision".into());
    }
    if spec.efforts.is_empty() {
        parts.push("No effort control".into());
    }
    parts.join(" · ")
}

/// The warning for a model the installed vendor CLI is too old to run.
pub(crate) fn cli_warning(spec: &ModelSpec) -> Option<String> {
    spec.needs_cli.as_ref().map(|need| {
        format!(
            "Needs {} {} or newer; {} is installed. Run `{}` to update.",
            need.cli, need.minimum, need.installed, need.update
        )
    })
}

pub(crate) struct Picker {
    pub(super) input: Entity<Composer>,
    pub(super) highlight: usize,
    query: String,
    pub(super) scroll: ScrollHandle,
    /// The providers' catalogues, read when the picker opens. Building one can read files.
    groups: Vec<Group>,
}

impl Picker {
    pub(super) fn new(window: &mut Window, cx: &mut Context<Workspace>) -> Self {
        let input = cx.new(|cx| {
            let mut field = Composer::new(cx);
            field.placeholder = "Search models and providers";
            field.list_nav = true;
            field
        });
        cx.observe(&input, |ws, input, cx| {
            let text = input.read(cx).text.clone();
            if text != ws.model_picker.query {
                ws.model_picker.query = text;
                ws.model_picker.highlight = 0;
                ws.model_picker.scroll.scroll_to_item(0);
                cx.notify();
            }
        })
        .detach();
        cx.subscribe_in(
            &input,
            window,
            |ws, _, ev: &ComposerEvent, window, cx| match ev {
                ComposerEvent::Send { .. } | ComposerEvent::Steer { .. } => {
                    ws.pick_highlighted_model(window, cx)
                }
                ComposerEvent::Stop => ws.close_model_picker(window, cx),
                ComposerEvent::Navigate(by) => {
                    let rows = ws.model_rows(cx);
                    if rows.is_empty() {
                        return;
                    }
                    let next = step(ws.model_picker.highlight, *by, rows.len());
                    ws.model_picker.highlight = next;
                    ws.model_picker
                        .scroll
                        .scroll_to_item(child_index(&rows, next));
                    cx.notify();
                }
                ComposerEvent::PasteFiles(_)
                | ComposerEvent::PopupNav(_)
                | ComposerEvent::PopupAccept
                | ComposerEvent::PopupDismiss => {}
            },
        )
        .detach();
        Self {
            input,
            highlight: 0,
            query: String::new(),
            scroll: ScrollHandle::new(),
            groups: Vec::new(),
        }
    }
}

impl Workspace {
    fn model_groups(&self) -> Vec<Group> {
        let mut groups: Vec<Group> = self
            .project
            .config
            .providers
            .iter()
            .map(|(id, cfg)| {
                Group::new(
                    id,
                    provider_display_name(id, cfg),
                    provider_route(cfg),
                    cfg.owns_agent_loop(),
                    zest_core::descriptor_from_config(id, cfg),
                )
            })
            .collect();
        disambiguate(&mut groups);
        groups
    }

    pub(super) fn model_rows(&self, cx: &App) -> Vec<Row> {
        rows(
            &self.model_picker.input.read(cx).text,
            &self.model_picker.groups,
        )
    }

    /// The chat's provider and model, with the provider's default standing in for an unset model.
    fn current_model(&self, groups: &[Group], cx: &App) -> (String, String) {
        let selected = self.chat(cx).options.lock().unwrap().clone();
        let model = selected.model.clone().unwrap_or_else(|| {
            groups
                .iter()
                .find(|g| g.id == selected.provider)
                .map(|g| g.default_model.clone())
                .unwrap_or_default()
        });
        (selected.provider, model)
    }

    /// Clears the search, highlights the current model and puts the focus in the search field.
    pub(super) fn open_model_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.model_picker.groups = self.model_groups();
        let groups = &self.model_picker.groups;
        let (provider, model) = self.current_model(groups, cx);
        let all = rows("", groups);
        let highlight = initial_highlight(&all, groups, &provider, &model);
        self.model_picker.input.update(cx, |field, cx| {
            field.text.clear();
            field.sel = 0..0;
            // Tell the platform's text input the field changed, or it puts back what it held.
            window.notify_text_input_changed(&field.focus);
            cx.notify();
        });
        self.model_picker.query.clear();
        self.model_picker.highlight = highlight;
        if !all.is_empty() {
            self.model_picker
                .scroll
                .scroll_to_item(child_index(&all, highlight));
        }
        window.focus(&self.model_picker.input.read(cx).focus.clone(), cx);
        cx.notify();
    }

    /// Closes the picker and gives the focus back to the chat's message field.
    pub(super) fn close_model_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.popover.as_ref().is_some_and(|p| p.tag() == "model") {
            self.popover = None;
        }
        let composer = self.chats[&self.active]
            .read(cx)
            .composer
            .read(cx)
            .focus
            .clone();
        window.focus(&composer, cx);
        cx.notify();
    }

    fn pick_highlighted_model(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let groups = &self.model_picker.groups;
        let rows = rows(&self.model_picker.input.read(cx).text, groups);
        if let Some(&(g, m)) = rows.get(self.model_picker.highlight) {
            let (provider, model) = (groups[g].id.clone(), groups[g].models[m].id.clone());
            self.pick_model(provider, model, window, cx);
        }
    }

    /// Picks a model. Picking the current model again keeps its effort; a model with efforts
    /// keeps the picker open so the effort can be set next.
    pub(super) fn pick_model(
        &mut self,
        provider: String,
        model: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.chats[&self.active].read(cx).turn_active {
            return;
        }
        let (current_provider, current_model) = self.current_model(&self.model_picker.groups, cx);
        if provider != current_provider || model != current_model {
            self.select_model(&provider, Some(model.clone()), None, window, cx);
        }
        let has_efforts = self
            .model_picker
            .groups
            .iter()
            .find(|g| g.id == provider)
            .and_then(|g| g.models.iter().find(|m| m.id == model))
            .is_some_and(|spec| !spec.efforts.is_empty());
        if has_efforts {
            self.open_model_picker(window, cx);
        } else {
            self.close_model_picker(window, cx);
        }
    }

    /// The picker card. `busy` disables every choice while a turn runs.
    pub(super) fn render_model_popover(&self, cx: &mut Context<Self>) -> AnyElement {
        let chat = self.chat(cx);
        let selected = chat.options.lock().unwrap().clone();
        let busy = self.chats[&self.active].read(cx).turn_active;
        let groups = &self.model_picker.groups;
        let (provider, model) = self.current_model(groups, cx);
        let current = groups.iter().find(|g| g.id == provider);
        let spec = current.and_then(|g| g.models.iter().find(|m| m.id == model));

        let mut card = div()
            .id("model-picker")
            .role(Role::Dialog)
            .aria_label("Choose model")
            .w(px(380.))
            .rounded(px(10.))
            .bg(rgb(theme::popover()))
            .border_1()
            .border_color(rgb(theme::border()))
            .shadow_lg()
            .p_2()
            .flex()
            .flex_col()
            .gap_2()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());

        if groups.is_empty() {
            let note = if self.project.demo {
                "Offline demo provider. Open a project to choose between its providers and models."
            } else {
                "No providers configured yet. Add one in Customize > Providers."
            };
            return card
                .child(
                    div()
                        .px_2()
                        .py_1()
                        .text_size(px(12.))
                        .text_color(rgb(theme::muted_foreground()))
                        .child(note),
                )
                .child(self.manage_providers_row(cx))
                .into_any_element();
        }

        // Header: what answers this chat now, and what that model can do.
        let effort_label = selected
            .effort
            .clone()
            .unwrap_or_else(|| "default effort".into());
        card = card.child(
            div()
                .px_2()
                .pt_1()
                .flex()
                .flex_col()
                .gap(px(2.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(theme::provider_icon_for(
                            &provider,
                            self.project.config.providers.get(&provider),
                            15.,
                        ))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_size(px(13.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(format!(
                                    "{} · {model}",
                                    current.map(|g| g.label.as_str()).unwrap_or(&provider)
                                )),
                        )
                        .child(
                            div()
                                .text_size(px(11.5))
                                .text_color(rgb(theme::muted_foreground()))
                                .child(effort_label),
                        ),
                )
                .when_some(spec, |d, spec| {
                    d.child(
                        div()
                            .id("model-capabilities")
                            .text_size(px(11.5))
                            .text_color(rgb(theme::muted_foreground()))
                            .child(capabilities(spec)),
                    )
                    .when_some(spec.resolves_to.clone(), |d, to| {
                        d.child(
                            div()
                                .text_size(px(11.5))
                                .text_color(rgb(theme::muted_foreground()))
                                .child(format!("Runs as {to}")),
                        )
                    })
                    .when_some(cli_warning(spec), |d, warning| {
                        d.child(
                            div()
                                .flex()
                                .items_start()
                                .gap_1()
                                .text_size(px(11.5))
                                .text_color(rgb(theme::destructive()))
                                .child(theme::icon(Icon::TriangleAlert, 12.).mt(px(2.)))
                                .child(div().flex_1().child(warning)),
                        )
                    })
                }),
        );

        if busy {
            card = card.child(
                div()
                    .id("model-busy-note")
                    .mx_1()
                    .px_2()
                    .py_1()
                    .rounded(px(6.))
                    .bg(alpha(theme::secondary(), 0.8))
                    .text_size(px(11.5))
                    .text_color(rgb(theme::muted_foreground()))
                    .child("Stop or finish this turn to change the model."),
            );
        }

        card = card.child(
            div()
                .mx_1()
                .px_1()
                .flex()
                .items_center()
                .gap_2()
                .child(theme::icon(Icon::Search, 13.).text_color(rgb(theme::muted_foreground())))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(self.model_picker.input.clone()),
                ),
        );

        let rows = self.model_rows(cx);
        let shared = shared_models(groups);
        let mut list = div()
            .id("model-list")
            .role(Role::ListBox)
            .aria_label("Model")
            .max_h(px(280.))
            .overflow_y_scroll()
            .track_scroll(&self.model_picker.scroll)
            .flex()
            .flex_col()
            .gap(px(1.));
        let mut last_group = None;
        for (index, &(g, m)) in rows.iter().enumerate() {
            let group = &groups[g];
            if last_group != Some(g) {
                last_group = Some(g);
                list = list.child(
                    div()
                        .px_2()
                        .pt_2()
                        .pb(px(2.))
                        .flex()
                        .flex_col()
                        .gap(px(1.))
                        .text_color(rgb(theme::muted_foreground()))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .text_size(px(10.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(theme::provider_icon_for(
                                    &group.id,
                                    self.project.config.providers.get(&group.id),
                                    12.,
                                ))
                                .child(group.label.to_uppercase())
                                .when(!group.label.eq_ignore_ascii_case(&group.id), |d| {
                                    d.child(
                                        div()
                                            .font_weight(FontWeight::NORMAL)
                                            .child(group.id.clone()),
                                    )
                                })
                                .when(group.cli, |d| d.child(ui::pill(None, "CLI"))),
                        )
                        .child(
                            div()
                                .pl(px(20.))
                                .text_size(px(11.))
                                .child(group.route),
                        ),
                );
            }
            let spec = &group.models[m];
            let is_current = group.id == provider && spec.id == model;
            let highlighted = index == self.model_picker.highlight;
            let (pick_provider, pick_model) = (group.id.clone(), spec.id.clone());
            list = list.child(
                div()
                    .id(SharedString::from(format!(
                        "model-row-{}-{}",
                        group.id, spec.id
                    )))
                    .role(Role::ListBoxOption)
                    .aria_label(SharedString::from(format!("{} {}", group.label, spec.id)))
                    .aria_selected(is_current)
                    .mx_1()
                    .px_2()
                    .py(px(5.))
                    .rounded(px(6.))
                    .flex()
                    .items_center()
                    .gap_2()
                    .text_size(px(12.5))
                    .when(highlighted, |d| d.bg(rgb(theme::selected_row())))
                    .when(busy, |d| d.opacity(0.55))
                    .when(!busy, |d| {
                        d.cursor_pointer()
                            .hover(|s| s.bg(rgb(theme::selected_row())))
                            .on_click(cx.listener(move |ws, _, w, cx| {
                                ws.pick_model(pick_provider.clone(), pick_model.clone(), w, cx)
                            }))
                    })
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .font_weight(if is_current {
                                FontWeight::SEMIBOLD
                            } else {
                                FontWeight::NORMAL
                            })
                            .child(spec.id.clone()),
                    )
                    .when(shared.contains(spec.id.as_str()), |d| {
                        d.child(
                            div()
                                .flex_none()
                                .text_size(px(10.5))
                                .text_color(rgb(theme::muted_foreground()))
                                .child(group.label.clone()),
                        )
                    })
                    .when(spec.id == group.default_model, |d| {
                        d.child(
                            div()
                                .text_size(px(10.5))
                                .text_color(rgb(theme::muted_foreground()))
                                .child("default"),
                        )
                    })
                    .when(spec.needs_cli.is_some(), |d| {
                        d.child(
                            theme::icon(Icon::TriangleAlert, 12.)
                                .text_color(rgb(theme::destructive())),
                        )
                    })
                    .child(div().size(px(14.)).flex_none().when(is_current, |d| {
                        d.child(theme::icon(Icon::Check, 13.).text_color(rgb(theme::primary())))
                    })),
            );
        }
        if rows.is_empty() {
            list = list.child(
                div()
                    .px_3()
                    .py_2()
                    .child(ui::hint("No models match your search.")),
            );
        }
        card = card.child(list);

        if let Some(spec) = spec.filter(|s| !s.efforts.is_empty()) {
            card = card.child(self.effort_track(
                &provider,
                &model,
                spec,
                selected.effort.as_deref(),
                busy,
                cx,
            ));
        }

        let at_default = selected.model.is_none() && selected.effort.is_none();
        let reset_provider = provider.clone();
        card = card.child(
            div()
                .pt_1()
                .border_t_1()
                .border_color(alpha(theme::border(), 0.7))
                .flex()
                .items_center()
                .justify_between()
                .child(self.manage_providers_row(cx))
                .child(
                    div()
                        .id("model-reset")
                        .role(Role::Button)
                        .aria_label("Reset model and effort to default")
                        .tab_index(0)
                        .px_2()
                        .py(px(5.))
                        .rounded(px(6.))
                        .flex()
                        .items_center()
                        .gap_1()
                        .text_size(px(12.))
                        .text_color(rgb(theme::muted_foreground()))
                        .when(busy || at_default, |d| d.opacity(0.45))
                        .when(!busy && !at_default, |d| {
                            d.cursor_pointer()
                                .hover(|s| {
                                    s.bg(rgb(theme::secondary()))
                                        .text_color(rgb(theme::foreground()))
                                })
                                .on_click(cx.listener(move |ws, _, w, cx| {
                                    ws.select_model(&reset_provider, None, None, w, cx);
                                }))
                        })
                        .child(theme::icon(Icon::RotateCcw, 12.))
                        .child("Reset to default"),
                ),
        );

        card.into_any_element()
    }

    /// The effort stops, Default first; the track fills up to the chosen stop.
    fn effort_track(
        &self,
        provider: &str,
        model: &str,
        spec: &ModelSpec,
        effort: Option<&str>,
        busy: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let stops: Vec<Option<String>> = std::iter::once(None)
            .chain(spec.efforts.iter().cloned().map(Some))
            .collect();
        let chosen = stops
            .iter()
            .position(|s| s.as_deref() == effort)
            .unwrap_or(0);
        let mut track = div()
            .id("effort-track")
            .role(Role::RadioGroup)
            .aria_label("Effort")
            .mx_1()
            .p(px(3.))
            .rounded(px(8.))
            .bg(alpha(theme::secondary(), 0.7))
            .flex()
            .gap(px(3.));
        for (index, stop) in stops.into_iter().enumerate() {
            let label = stop.clone().unwrap_or_else(|| "Default".into());
            let on = index == chosen;
            let filled = index <= chosen && chosen > 0;
            let (p, m) = (provider.to_owned(), model.to_owned());
            track = track.child(
                div()
                    .id(SharedString::from(format!("effort-{label}")))
                    .role(Role::RadioButton)
                    .aria_label(SharedString::from(format!("Effort {label}")))
                    .aria_toggled(if on {
                        accesskit::Toggled::True
                    } else {
                        accesskit::Toggled::False
                    })
                    .tab_index(0)
                    .flex_1()
                    .min_w_0()
                    .h(px(26.))
                    .rounded(px(6.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(11.5))
                    .truncate()
                    .font_weight(if on {
                        FontWeight::SEMIBOLD
                    } else {
                        FontWeight::NORMAL
                    })
                    .text_color(rgb(if on {
                        theme::foreground()
                    } else {
                        theme::muted_foreground()
                    }))
                    .when(filled, |d| {
                        d.bg(alpha(theme::primary(), if on { 0.32 } else { 0.14 }))
                    })
                    .when(on && !filled, |d| d.bg(rgb(theme::popover())))
                    .when(busy, |d| d.opacity(0.55))
                    .when(!busy, |d| {
                        d.cursor_pointer()
                            .hover(|s| s.text_color(rgb(theme::foreground())))
                            .on_click(cx.listener(move |ws, _, w, cx| {
                                ws.select_model(&p, Some(m.clone()), stop.clone(), w, cx);
                            }))
                    })
                    .child(label),
            );
        }
        div()
            .flex()
            .flex_col()
            .gap_1()
            .child(
                div()
                    .px_2()
                    .text_size(px(10.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(theme::muted_foreground()))
                    .child("EFFORT"),
            )
            .child(track)
    }

    fn manage_providers_row(&self, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .id("menu-manage-providers")
            .role(Role::Button)
            .aria_label("Manage providers")
            .tab_index(0)
            .cursor_pointer()
            .px_2()
            .py(px(5.))
            .rounded(px(6.))
            .flex()
            .items_center()
            .gap_2()
            .text_size(px(12.))
            .text_color(rgb(theme::muted_foreground()))
            .hover(|s| {
                s.bg(rgb(theme::secondary()))
                    .text_color(rgb(theme::foreground()))
            })
            .on_click(cx.listener(|ws, _, w, cx| {
                ws.popover = None;
                ws.page(Panel::Providers, w, cx);
            }))
            .child(theme::icon(Icon::Settings, 13.))
            .child("Manage providers…")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(id: &str, efforts: &[&str]) -> ModelSpec {
        ModelSpec {
            id: id.into(),
            efforts: efforts.iter().map(|e| e.to_string()).collect(),
            context_window: 0,
            supports_tools: true,
            supports_vision: false,
            resolves_to: None,
            needs_cli: None,
        }
    }

    fn groups() -> Vec<Group> {
        vec![
            Group {
                id: "anthropic".into(),
                label: "Anthropic".into(),
                route: "API",
                cli: false,
                default_model: "claude-opus-5-5".into(),
                models: vec![
                    spec("claude-opus-5-5", &["low", "high"]),
                    spec("claude-haiku-5-5", &[]),
                ],
            },
            Group {
                id: "codex".into(),
                label: "Codex CLI".into(),
                route: "CLI",
                cli: true,
                default_model: "gpt-6.2-sol".into(),
                models: vec![
                    spec("gpt-6.2-sol", &["low", "medium", "high"]),
                    spec("gpt-6-luna", &[]),
                ],
            },
        ]
    }

    #[::core::prelude::v1::test]
    fn an_empty_search_lists_every_model_in_provider_order() {
        assert_eq!(rows("", &groups()), vec![(0, 0), (0, 1), (1, 0), (1, 1)]);
    }

    #[::core::prelude::v1::test]
    fn search_matches_model_ids_and_whole_provider_names() {
        let groups = groups();
        assert_eq!(rows("haiku", &groups), vec![(0, 1)]);
        assert_eq!(
            rows("codex", &groups),
            vec![(1, 0), (1, 1)],
            "a provider name lists all its models"
        );
        assert_eq!(
            rows("cli", &groups),
            vec![(1, 0), (1, 1)],
            "letters scattered through an id do not match"
        );
        assert_eq!(
            rows("Codex  LUNA", &groups),
            vec![(1, 1)],
            "every word narrows, in any case"
        );
        assert_eq!(rows("6 sol", &groups), vec![(1, 0)]);
        assert!(rows("zzz", &groups).is_empty());
    }

    #[::core::prelude::v1::test]
    fn search_matches_the_model_an_alias_resolves_to() {
        let mut groups = groups();
        groups[0].models.push(ModelSpec {
            resolves_to: Some("claude-opus-5-5-20260501".into()),
            ..spec("opus", &[])
        });
        assert_eq!(rows("20260501", &groups), vec![(0, 2)]);
    }

    #[::core::prelude::v1::test]
    fn an_empty_catalogue_still_offers_the_default_model() {
        let descriptor = ProviderDescriptor {
            id: "x".into(),
            default_model: "m1".into(),
            models: vec![],
        };
        let group = Group::new("x", "X".into(), "API", false, descriptor);
        assert_eq!(group.models.len(), 1);
        assert_eq!(group.models[0].id, "m1");
    }

    #[::core::prelude::v1::test]
    fn the_current_model_is_highlighted_first() {
        let groups = groups();
        let all = rows("", &groups);
        assert_eq!(initial_highlight(&all, &groups, "codex", "gpt-6-luna"), 3);
        assert_eq!(initial_highlight(&all, &groups, "codex", "gone"), 0);
    }

    #[::core::prelude::v1::test]
    fn the_highlight_wraps_at_both_ends() {
        assert_eq!(step(0, -1, 4), 3);
        assert_eq!(step(3, 1, 4), 0);
        assert_eq!(step(1, 1, 4), 2);
        assert_eq!(step(0, 1, 0), 0);
    }

    #[::core::prelude::v1::test]
    fn a_rows_child_index_counts_the_provider_headings_before_it() {
        let all = rows("", &groups());
        assert_eq!(child_index(&all, 0), 1);
        assert_eq!(child_index(&all, 1), 2);
        assert_eq!(child_index(&all, 2), 4);
        assert_eq!(child_index(&all, 3), 5);
    }

    #[::core::prelude::v1::test]
    fn providers_that_share_a_name_add_their_id() {
        let mut groups = groups();
        groups[1].label = "Anthropic".into();
        groups.push(Group {
            id: "solo".into(),
            label: "Solo".into(),
            route: "API",
            cli: false,
            default_model: "m".into(),
            models: vec![],
        });
        disambiguate(&mut groups);
        let labels: Vec<_> = groups.iter().map(|g| g.label.as_str()).collect();
        assert_eq!(
            labels,
            ["Anthropic", "Anthropic (codex)", "Solo"],
            "a name that is its own id stays as it is"
        );
    }

    /// The reported confusion: Codex CLI and a ChatGPT account both list gpt-6.3-astra, and
    /// once the headings scrolled away the two rows looked the same.
    #[::core::prelude::v1::test]
    fn a_model_two_providers_list_is_marked_shared() {
        let mut groups = groups();
        groups.push(Group {
            id: "codex-chatgpt".into(),
            label: "ChatGPT".into(),
            route: "Your ChatGPT account",
            cli: false,
            default_model: "gpt-6.2-sol".into(),
            models: vec![spec("gpt-6.2-sol", &[]), spec("gpt-6.3-astra", &[])],
        });
        assert_eq!(shared_models(&groups), HashSet::from(["gpt-6.2-sol"]));
        assert!(
            shared_models(&groups[..2]).is_empty(),
            "a model only one provider lists is not marked"
        );
    }

    #[::core::prelude::v1::test]
    fn a_million_token_window_reads_as_1m() {
        assert_eq!(context_size(1_000_000), "1M");
        assert_eq!(context_size(1_500_000), "1.5M");
        assert_eq!(context_size(200_000), "200K");
    }

    #[::core::prelude::v1::test]
    fn capabilities_name_context_tools_vision_and_missing_effort() {
        let mut model = spec("m", &[]);
        model.context_window = 200_000;
        model.supports_vision = true;
        assert_eq!(
            capabilities(&model),
            "200K context · Tools · Vision · No effort control"
        );
        let text_only = ModelSpec {
            supports_tools: false,
            ..spec("t", &["high"])
        };
        assert_eq!(capabilities(&text_only), "Text only");
    }

    #[::core::prelude::v1::test]
    fn a_too_old_cli_is_named_with_its_update_command() {
        let mut model = spec("m", &[]);
        assert_eq!(cli_warning(&model), None);
        model.needs_cli = Some(zest_core::provider::CliRequirement {
            cli: "Claude Code".into(),
            minimum: "2.1.0".into(),
            installed: "2.0.3".into(),
            update: "claude update".into(),
        });
        assert_eq!(
            cli_warning(&model).as_deref(),
            Some(
                "Needs Claude Code 2.1.0 or newer; 2.0.3 is installed. Run `claude update` to update."
            )
        );
    }
}
