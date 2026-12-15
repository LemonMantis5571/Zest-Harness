//! Workbench > Changes, reviewed one hunk at a time.
//!
//! Each hunk can be accepted or rejected (A / R, U to undo); the next undecided hunk takes the
//! focus (J / K or the arrows move it), and S switches between the unified and split views. A
//! decided hunk folds to the text it leaves behind. Accepting keeps a hunk as it is on disk;
//! only "Revert rejected" (Enter) changes files, by taking the rejected hunks back out of the
//! working tree through `zest_core::workspace_changes::revert_hunks`.

use super::*;
use crate::theme::{self, Icon, MONO, alpha, icon};
use crate::ui::{self, Variant};
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use zest_core::diff_review::{self, FilePatch, Hunk, HunkLine, LineKind};

actions!(
    changes_review,
    [
        AcceptHunk,
        RejectHunk,
        UndoHunk,
        NextHunk,
        PreviousHunk,
        ToggleDiffLayout,
        RevertRejected
    ]
);

const CONTEXT: &str = "ChangesReview";
const REVERTING: &str = "Reverting…";
/// Diff lines drawn at once. Hunks past it show only their header, so a huge change set does not
/// lay out thousands of rows.
const LINE_BUDGET: usize = 1_500;
const ROW_HEIGHT: f32 = 18.;

pub(super) fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("a", AcceptHunk, Some(CONTEXT)),
        KeyBinding::new("r", RejectHunk, Some(CONTEXT)),
        KeyBinding::new("u", UndoHunk, Some(CONTEXT)),
        KeyBinding::new("j", NextHunk, Some(CONTEXT)),
        KeyBinding::new("down", NextHunk, Some(CONTEXT)),
        KeyBinding::new("k", PreviousHunk, Some(CONTEXT)),
        KeyBinding::new("up", PreviousHunk, Some(CONTEXT)),
        KeyBinding::new("s", ToggleDiffLayout, Some(CONTEXT)),
        KeyBinding::new("enter", RevertRejected, Some(CONTEXT)),
    ]);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Verdict {
    Accept,
    Reject,
}

/// The hunks of the current snapshot and the verdicts given so far. Verdicts are keyed by hunk
/// id, so a reload keeps the ones whose hunks are unchanged and drops the rest.
#[derive(Default)]
pub(super) struct Review {
    files: Vec<FilePatch>,
    verdicts: HashMap<String, Verdict>,
    focused: Option<String>,
    split: bool,
}

impl Review {
    pub(super) fn load(&mut self, snapshot: &zest_core::WorkspaceChangeSet) {
        self.files = zest_core::workspace_changes::split_diff_by_file(&snapshot.diff)
            .into_iter()
            .map(|(path, patch)| diff_review::parse_file_patch(&path, &patch))
            .filter(|file| !file.hunks.is_empty())
            .collect();
        let present: HashSet<&str> = self
            .files
            .iter()
            .flat_map(|file| file.hunks.iter().map(|hunk| hunk.id.as_str()))
            .collect();
        self.verdicts.retain(|id, _| present.contains(id.as_str()));
        if self
            .focused
            .as_deref()
            .is_some_and(|id| !present.contains(id))
        {
            self.focused = None;
        }
    }

    fn visible<'a>(&'a self, only: Option<&'a str>) -> impl Iterator<Item = &'a FilePatch> + 'a {
        self.files
            .iter()
            .filter(move |file| only.is_none_or(|path| path == file.path))
    }

    /// Visible hunk ids in page order, with whether each can be decided.
    fn order(&self, only: Option<&str>) -> Vec<(String, bool)> {
        self.visible(only)
            .flat_map(|file| {
                file.hunks
                    .iter()
                    .map(|hunk| (hunk.id.clone(), hunk.complete))
            })
            .collect()
    }

    fn pending(&self, id: &str, complete: bool) -> bool {
        complete && !self.verdicts.contains_key(id)
    }

    /// (accepted, rejected, undecided) over the visible files, the ones a revert would touch.
    pub(super) fn tally(&self, only: Option<&str>) -> (usize, usize, usize) {
        let mut counts = (0, 0, 0);
        for hunk in self
            .visible(only)
            .flat_map(|file| &file.hunks)
            .filter(|hunk| hunk.complete)
        {
            match self.verdicts.get(&hunk.id) {
                Some(Verdict::Accept) => counts.0 += 1,
                Some(Verdict::Reject) => counts.1 += 1,
                None => counts.2 += 1,
            }
        }
        counts
    }

    /// Gives `id` a verdict (or clears it) and, after a verdict, moves on to the next undecided
    /// hunk, wrapping to the top; it stays put once every hunk is decided.
    pub(super) fn set(&mut self, id: &str, verdict: Option<Verdict>, only: Option<&str>) {
        let order = self.order(only);
        if !order.iter().any(|(hunk, complete)| hunk == id && *complete) {
            return;
        }
        match verdict {
            Some(verdict) => self.verdicts.insert(id.to_string(), verdict),
            None => self.verdicts.remove(id),
        };
        self.focused = Some(id.to_string());
        if verdict.is_none() {
            return;
        }
        let at = order
            .iter()
            .position(|(hunk, _)| hunk == id)
            .map_or(0, |i| i + 1);
        if let Some((next, _)) = order[at..]
            .iter()
            .chain(&order[..at])
            .find(|(hunk, complete)| self.pending(hunk, *complete))
        {
            self.focused = Some(next.clone());
        }
    }

    /// Applies `verdict` to the focused hunk, or to the first undecided one when none is focused.
    fn decide_focused(&mut self, verdict: Option<Verdict>, only: Option<&str>) {
        let order = self.order(only);
        let target = self
            .focused
            .clone()
            .filter(|id| order.iter().any(|(hunk, _)| hunk == id))
            .or_else(|| {
                order
                    .iter()
                    .find(|(hunk, complete)| self.pending(hunk, *complete))
                    .map(|(hunk, _)| hunk.clone())
            });
        if let Some(id) = target {
            self.set(&id, verdict, only);
        }
    }

    /// Gives every undecided visible hunk the same verdict.
    pub(super) fn decide_rest(&mut self, verdict: Verdict, only: Option<&str>) {
        for (id, complete) in self.order(only) {
            if self.pending(&id, complete) {
                self.verdicts.insert(id, verdict);
            }
        }
    }

    fn step(&mut self, forward: bool, only: Option<&str>) {
        let order = self.order(only);
        if order.is_empty() {
            return;
        }
        let current = self
            .focused
            .as_ref()
            .and_then(|id| order.iter().position(|(hunk, _)| hunk == id));
        let next = match current {
            None => 0,
            Some(at) if forward => (at + 1).min(order.len() - 1),
            Some(at) => at.saturating_sub(1),
        };
        self.focused = Some(order[next].0.clone());
    }

    /// Rejected hunk ids of the visible files, grouped by file in page order. Verdicts on files
    /// that are not shown are kept but not acted on.
    pub(super) fn rejected_by_file(&self, only: Option<&str>) -> Vec<(String, Vec<String>)> {
        self.visible(only)
            .filter_map(|file| {
                let ids: Vec<String> = file
                    .hunks
                    .iter()
                    .filter(|hunk| self.verdicts.get(&hunk.id) == Some(&Verdict::Reject))
                    .map(|hunk| hunk.id.clone())
                    .collect();
                (!ids.is_empty()).then(|| (file.path.clone(), ids))
            })
            .collect()
    }

    /// A file's hunk ids in order; the scripted workspace scenario decides hunks through these.
    pub(super) fn hunk_ids(&self, path: &str) -> Vec<String> {
        self.visible(Some(path))
            .flat_map(|file| file.hunks.iter().map(|hunk| hunk.id.clone()))
            .collect()
    }
}

impl Workspace {
    fn review_only(&self) -> Option<String> {
        self.changes.selected_file.clone()
    }

    fn review_decide(&mut self, verdict: Option<Verdict>, cx: &mut Context<Self>) {
        let only = self.review_only();
        self.changes.review.decide_focused(verdict, only.as_deref());
        cx.notify();
    }

    fn review_set(&mut self, id: &str, verdict: Option<Verdict>, cx: &mut Context<Self>) {
        let only = self.review_only();
        self.changes.review.set(id, verdict, only.as_deref());
        cx.notify();
    }

    fn review_step(&mut self, forward: bool, cx: &mut Context<Self>) {
        let only = self.review_only();
        self.changes.review.step(forward, only.as_deref());
        cx.notify();
    }

    fn review_decide_rest(&mut self, verdict: Verdict, cx: &mut Context<Self>) {
        let only = self.review_only();
        self.changes.review.decide_rest(verdict, only.as_deref());
        cx.notify();
    }

    fn review_toggle_layout(&mut self, cx: &mut Context<Self>) {
        self.changes.review.split = !self.changes.review.split;
        cx.notify();
    }

    /// Takes every rejected hunk back out of the working tree, then reloads the changes.
    pub(super) fn revert_rejected(&mut self, cx: &mut Context<Self>) {
        let only = self.review_only();
        let groups = self.changes.review.rejected_by_file(only.as_deref());
        if groups.is_empty() || self.changes.busy_action.is_some() {
            return;
        }
        let root = self.project.path.clone();
        let base = self
            .chat(cx)
            .thread
            .lock()
            .unwrap()
            .git_context
            .clone()
            .unwrap_or_default()
            .start_commit;
        self.changes.busy_action = Some(REVERTING);
        self.changes.action_notice = None;
        cx.notify();
        let task = native::executor().spawn(async move {
            let mut reverted = 0;
            let mut failures = Vec::new();
            for (path, ids) in groups {
                match zest_core::workspace_changes::revert_hunks(
                    &root,
                    base.as_deref(),
                    &path,
                    &ids,
                )
                .await
                {
                    Ok(count) => reverted += count,
                    Err(error) => failures.push(error.to_string()),
                }
            }
            (reverted, failures)
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |ws, cx| {
                ws.changes.busy_action = None;
                let (reverted, failures) = match result {
                    Ok(outcome) => outcome,
                    Err(error) => (0, vec![error.to_string()]),
                };
                if let Some(first) = failures.first() {
                    let more = match failures.len() {
                        1 => String::new(),
                        n => format!(" ({} more files failed)", n - 1),
                    };
                    let message = format!("{first}{more}");
                    ws.changes.action_notice = Some((true, message.clone()));
                    ws.toast(ToastKind::Error, message, cx);
                } else {
                    let message = format!(
                        "Reverted {reverted} {}.",
                        if reverted == 1 { "hunk" } else { "hunks" }
                    );
                    ws.changes.action_notice = Some((false, message.clone()));
                    ws.toast(ToastKind::Info, message, cx);
                }
                ws.load_changes(cx);
                if let Some(chat_root) = ws.chats.get(&ws.active).cloned() {
                    chat_root.update(cx, |r, cx| r.refresh_git_stats(cx));
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// The review: a toolbar with progress and actions, then each file's hunks.
    pub(super) fn review_body(&self, cx: &mut Context<Self>) -> AnyElement {
        let review = &self.changes.review;
        let only = self.changes.selected_file.as_deref();
        let files: Vec<&FilePatch> = review.visible(only).collect();
        let mut column = div().flex().flex_col().gap_3();
        if files.is_empty() {
            column = column.child(ui::hint("No text changes to review here."));
        } else {
            column = column.child(self.review_toolbar(&files, cx));
            let mut budget = LINE_BUDGET;
            for file in files {
                column = column.child(self.review_file(file, &mut budget, cx));
            }
        }
        div()
            .id("changes-review")
            .key_context(CONTEXT)
            .track_focus(&self.changes.review_focus)
            .on_action(
                cx.listener(|ws, _: &AcceptHunk, _, cx| {
                    ws.review_decide(Some(Verdict::Accept), cx)
                }),
            )
            .on_action(
                cx.listener(|ws, _: &RejectHunk, _, cx| {
                    ws.review_decide(Some(Verdict::Reject), cx)
                }),
            )
            .on_action(cx.listener(|ws, _: &UndoHunk, _, cx| ws.review_decide(None, cx)))
            .on_action(cx.listener(|ws, _: &NextHunk, _, cx| ws.review_step(true, cx)))
            .on_action(cx.listener(|ws, _: &PreviousHunk, _, cx| ws.review_step(false, cx)))
            .on_action(cx.listener(|ws, _: &ToggleDiffLayout, _, cx| ws.review_toggle_layout(cx)))
            .on_action(cx.listener(|ws, _: &RevertRejected, _, cx| ws.revert_rejected(cx)))
            .child(column)
            .into_any_element()
    }

    fn review_toolbar(&self, files: &[&FilePatch], cx: &mut Context<Self>) -> Div {
        let review = &self.changes.review;
        let (accepted, rejected, undecided) = review.tally(self.changes.selected_file.as_deref());
        let hunks: Vec<&Hunk> = files.iter().flat_map(|file| &file.hunks).collect();
        let reverting = self.changes.busy_action == Some(REVERTING);

        let mut progress = div().flex().items_center().gap(px(2.));
        // One mark per hunk reads well up to a few dozen; past that the marks get too thin.
        for hunk in hunks.iter().take(48) {
            let color = match review.verdicts.get(&hunk.id) {
                Some(Verdict::Accept) => alpha(theme::primary(), 0.9),
                Some(Verdict::Reject) => alpha(theme::destructive(), 0.9),
                None if review.focused.as_deref() == Some(hunk.id.as_str()) => {
                    alpha(theme::link(), 0.9)
                }
                None => alpha(theme::muted_foreground(), 0.25),
            };
            progress = progress.child(div().w(px(14.)).h(px(3.)).rounded_full().bg(color));
        }

        let mut summary = vec![];
        if accepted > 0 {
            summary.push(format!("{accepted} accepted"));
        }
        if rejected > 0 {
            summary.push(format!("{rejected} rejected"));
        }
        if undecided > 0 {
            summary.push(format!("{undecided} to review"));
        }

        let mut actions = div().flex().flex_wrap().items_center().gap_2();
        if undecided > 0 {
            actions = actions
                .child(ui::button(
                    "review-reject-rest",
                    Variant::Ghost,
                    None,
                    "Reject rest",
                    cx.listener(|ws, _, _, cx| ws.review_decide_rest(Verdict::Reject, cx)),
                ))
                .child(ui::button(
                    "review-accept-rest",
                    Variant::Ghost,
                    None,
                    "Accept rest",
                    cx.listener(|ws, _, _, cx| ws.review_decide_rest(Verdict::Accept, cx)),
                ));
        }
        let revert_label = if reverting {
            "Reverting…".to_string()
        } else {
            format!("Revert {rejected} rejected")
        };
        actions = actions.child(
            div()
                .when(rejected == 0 || reverting, |d| d.opacity(0.5))
                .child(
                    ui::button(
                        "review-revert",
                        Variant::Primary,
                        Some(if reverting {
                            Icon::LoaderCircle
                        } else {
                            Icon::RotateCcw
                        }),
                        revert_label,
                        cx.listener(|ws, _, _, cx| ws.revert_rejected(cx)),
                    )
                    .child(kbd("↵", true)),
                ),
        );

        ui::card()
            .rounded(px(10.))
            .p_3()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_size(px(13.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(theme::foreground()))
                                    .child("Review"),
                            )
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(rgb(theme::muted_foreground()))
                                    .child(format!(
                                        "{} {} in {} {}",
                                        hunks.len(),
                                        if hunks.len() == 1 { "hunk" } else { "hunks" },
                                        files.len(),
                                        if files.len() == 1 { "file" } else { "files" }
                                    )),
                            ),
                    )
                    .child(layout_switch(review.split, cx)),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_3()
                            .child(progress)
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(rgb(theme::secondary_foreground()))
                                    .child(summary.join(" · ")),
                            ),
                    )
                    .child(actions),
            )
            .child(ui::hint(
                "Click a hunk, then A accept · R reject · U undo · J/K move · S split view · Enter revert rejected. Accepting keeps a hunk as it is.",
            ))
    }

    fn review_file(&self, file: &FilePatch, budget: &mut usize, cx: &mut Context<Self>) -> Div {
        let additions: usize = file.hunks.iter().map(Hunk::additions).sum();
        let deletions: usize = file.hunks.iter().map(Hunk::deletions).sum();
        let (dir, name) = match file.path.rsplit_once('/') {
            Some((dir, name)) => (format!("{dir}/"), name.to_string()),
            None => (String::new(), file.path.clone()),
        };
        let mut card = ui::card()
            .rounded(px(10.))
            .p_2()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .px_1()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(icon(Icon::FileDiff, 14.).text_color(rgb(theme::muted_foreground())))
                    .child(
                        div()
                            .flex()
                            .min_w_0()
                            .truncate()
                            .font_family(MONO)
                            .text_size(px(12.))
                            .child(div().text_color(rgb(theme::muted_foreground())).child(dir))
                            .child(
                                div()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(theme::foreground()))
                                    .child(name),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(11.5))
                            .text_color(rgb(theme::primary()))
                            .child(format!("+{additions}")),
                    )
                    .child(
                        div()
                            .text_size(px(11.5))
                            .text_color(rgb(theme::destructive()))
                            .child(format!("−{deletions}")),
                    )
                    .child(change_blocks(additions, deletions)),
            );
        for hunk in &file.hunks {
            card = card.child(self.review_hunk(&file.path, hunk, budget, cx));
        }
        card
    }

    fn review_hunk(
        &self,
        path: &str,
        hunk: &Hunk,
        budget: &mut usize,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let review = &self.changes.review;
        let verdict = review.verdicts.get(&hunk.id).copied();
        let focused = review.focused.as_deref() == Some(hunk.id.as_str());
        let lines_label = lines_label(hunk);
        let spoken = lines_spoken(hunk);
        let id = hunk.id.clone();

        let mut controls = div().flex().items_center().gap_1();
        match verdict {
            _ if !hunk.complete => {
                controls = controls.child(
                    div()
                        .text_size(px(11.5))
                        .text_color(rgb(theme::muted_foreground()))
                        .child("Cut off by the patch size limit"),
                );
            }
            None => {
                let (reject, accept) = (id.clone(), id.clone());
                controls = controls
                    .child(
                        ui::button(
                            SharedString::from(format!("review-reject-{id}")),
                            Variant::Ghost,
                            Some(Icon::X),
                            "Reject",
                            cx.listener(move |ws, _, _, cx| {
                                ws.review_set(&reject, Some(Verdict::Reject), cx)
                            }),
                        )
                        .aria_label(format!("Reject {spoken} of {path}"))
                        .child(kbd("R", false)),
                    )
                    .child(
                        ui::button(
                            SharedString::from(format!("review-accept-{id}")),
                            Variant::Outline,
                            Some(Icon::Check),
                            "Accept",
                            cx.listener(move |ws, _, _, cx| {
                                ws.review_set(&accept, Some(Verdict::Accept), cx)
                            }),
                        )
                        .aria_label(format!("Accept {spoken} of {path}"))
                        .child(kbd("A", false)),
                    );
            }
            Some(verdict) => {
                let undo = id.clone();
                let (label, color) = match verdict {
                    Verdict::Accept => ("Accepted", theme::primary()),
                    Verdict::Reject => ("Rejected", theme::destructive()),
                };
                controls = controls
                    .child(
                        ui::button(
                            SharedString::from(format!("review-undo-{id}")),
                            Variant::Ghost,
                            None,
                            "Undo",
                            cx.listener(move |ws, _, _, cx| ws.review_set(&undo, None, cx)),
                        )
                        .aria_label(format!("Undo {spoken} of {path}")),
                    )
                    .child(
                        div()
                            .h(px(22.))
                            .px(px(8.))
                            .flex()
                            .items_center()
                            .rounded_full()
                            .bg(alpha(color, 0.14))
                            .text_size(px(11.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(color))
                            .child(label),
                    );
            }
        }

        let header = div()
            .h(px(34.))
            .px(px(10.))
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .bg(alpha(theme::secondary(), 0.45))
            .border_b_1()
            .border_color(rgb(theme::soft_border()))
            .child(
                div()
                    .flex()
                    .min_w_0()
                    .items_center()
                    .gap_2()
                    .text_size(px(11.5))
                    .when(!hunk.section.is_empty(), |d| {
                        d.child(
                            div()
                                .min_w_0()
                                .truncate()
                                .font_family(MONO)
                                .text_color(rgb(theme::foreground()))
                                .child(format!("ƒ {}", hunk.section)),
                        )
                    })
                    .child(
                        div()
                            .flex_none()
                            .text_color(rgb(theme::muted_foreground()))
                            .child(lines_label.clone()),
                    ),
            )
            .child(controls);

        let body_lines = match verdict {
            None => hunk.lines.len(),
            Some(_) => {
                hunk.lines
                    .iter()
                    .filter(|l| l.kind == LineKind::Context)
                    .count()
                    + hunk.additions().max(hunk.deletions())
            }
        };
        let body = if body_lines > *budget {
            div()
                .px(px(10.))
                .py_2()
                .text_size(px(11.5))
                .text_color(rgb(theme::muted_foreground()))
                .child("Not drawn, to keep the page fast. Select this file in the list to see it.")
        } else {
            *budget -= body_lines;
            match verdict {
                None if review.split => split_lines(hunk),
                None => unified_lines(hunk),
                Some(Verdict::Accept) => kept_lines(hunk, LineKind::Removed),
                Some(Verdict::Reject) => kept_lines(hunk, LineKind::Added),
            }
        };

        let focus_id = id.clone();
        div()
            .id(SharedString::from(format!("review-hunk-{id}")))
            .rounded(px(8.))
            .overflow_hidden()
            .border_1()
            .border_color(alpha(
                if focused {
                    theme::link()
                } else {
                    theme::border()
                },
                1.,
            ))
            .when(focused, |d| d.shadow_sm())
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |ws, _, window, cx| {
                    ws.changes.review.focused = Some(focus_id.clone());
                    window.focus(&ws.changes.review_focus, cx);
                    cx.notify();
                }),
            )
            .child(header)
            .child(body)
    }
}

/// "Lines 12–16" on the new side, or the old side for a hunk that only removes.
fn lines_label(hunk: &Hunk) -> String {
    match line_span(hunk) {
        (start, None) => format!("Line {start}"),
        (start, Some(end)) => format!("Lines {start}–{end}"),
    }
}

/// The same lines in words, for accessible names: "lines 12 to 16".
fn lines_spoken(hunk: &Hunk) -> String {
    match line_span(hunk) {
        (start, None) => format!("line {start}"),
        (start, Some(end)) => format!("lines {start} to {end}"),
    }
}

fn line_span(hunk: &Hunk) -> (u32, Option<u32>) {
    let (start, len) = if hunk.new_len > 0 {
        (hunk.new_start, hunk.new_len)
    } else {
        (hunk.old_start, hunk.old_len)
    };
    (start, (len > 1).then(|| start + len - 1))
}

/// Ten small blocks splitting a file's added and removed lines, like a diffstat.
fn change_blocks(additions: usize, deletions: usize) -> Div {
    const BLOCKS: usize = 10;
    let total = (additions + deletions).max(1);
    let added = (additions * BLOCKS + total / 2) / total;
    let removed = ((deletions * BLOCKS + total / 2) / total).min(BLOCKS - added);
    let mut row = div().flex().items_center().gap(px(1.)).ml_1();
    for block in 0..BLOCKS {
        let color = if block < added {
            alpha(theme::primary(), 0.85)
        } else if block < added + removed {
            alpha(theme::destructive(), 0.85)
        } else {
            alpha(theme::muted_foreground(), 0.2)
        };
        row = row.child(div().w(px(3.)).h(px(10.)).rounded(px(1.)).bg(color));
    }
    row
}

fn kbd(key: &'static str, on_primary: bool) -> Div {
    let base = if on_primary {
        theme::ON_PRIMARY
    } else {
        theme::muted_foreground()
    };
    div()
        .ml_1()
        .px(px(4.))
        .h(px(16.))
        .flex()
        .items_center()
        .rounded(px(4.))
        .border_1()
        .border_color(alpha(base, 0.4))
        .font_family(MONO)
        .text_size(px(10.))
        .text_color(alpha(base, 0.85))
        .child(key)
}

fn layout_switch(split: bool, cx: &mut Context<Workspace>) -> Div {
    let option =
        |id: &'static str, label: &'static str, selected: bool, cx: &mut Context<Workspace>| {
            div()
                .id(id)
                .role(Role::RadioButton)
                .aria_label(format!("{label} diff"))
                .aria_toggled(if selected {
                    accesskit::Toggled::True
                } else {
                    accesskit::Toggled::False
                })
                .tab_index(0)
                .cursor_pointer()
                .h(px(24.))
                .px(px(10.))
                .flex()
                .items_center()
                .rounded(px(6.))
                .text_size(px(12.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(rgb(if selected {
                    theme::foreground()
                } else {
                    theme::muted_foreground()
                }))
                .when(selected, |d| d.bg(rgb(theme::card())).shadow_sm())
                .when(!selected, |d| {
                    d.hover(|s| s.text_color(rgb(theme::foreground())))
                })
                .child(label)
                .on_click(cx.listener(move |ws, _, _, cx| {
                    if !selected {
                        ws.review_toggle_layout(cx);
                    }
                }))
        };
    div()
        .p(px(2.))
        .flex()
        .gap(px(2.))
        .rounded(px(8.))
        .bg(alpha(theme::secondary(), 0.8))
        .child(option("review-unified", "Unified", !split, cx))
        .child(option("review-split", "Split", split, cx))
}

fn line_colors(kind: LineKind) -> (Option<Hsla>, Hsla, &'static str) {
    match kind {
        LineKind::Added => (
            Some(alpha(theme::primary(), 0.12)),
            alpha(theme::primary(), 0.9),
            "+",
        ),
        LineKind::Removed => (
            Some(alpha(theme::destructive(), 0.12)),
            alpha(theme::destructive(), 0.9),
            "−",
        ),
        LineKind::Context => (None, alpha(theme::muted_foreground(), 0.0), " "),
    }
}

fn code_box() -> Div {
    div()
        .py_1()
        .bg(rgb(theme::input_bg()))
        .font_family(MONO)
        .text_size(px(12.))
        .line_height(px(ROW_HEIGHT))
        .flex()
        .flex_col()
}

/// One diff row: line number, marker and text, with the edited span of a changed line marked.
fn diff_row(number: Option<u32>, line: &HunkLine, span: Option<Range<usize>>, plain: bool) -> Div {
    let kind = if plain { LineKind::Context } else { line.kind };
    let (bg, accent, marker) = line_colors(kind);
    let text = if line.text.is_empty() {
        " ".to_string()
    } else {
        line.text.clone()
    };
    let mut styled = StyledText::new(SharedString::from(text));
    if let Some(span) = span.filter(|span| !span.is_empty() && span.end <= line.text.len()) {
        let mark = match kind {
            LineKind::Added => alpha(theme::primary(), 0.32),
            _ => alpha(theme::destructive(), 0.32),
        };
        styled = styled.with_highlights(vec![(
            span,
            HighlightStyle {
                background_color: Some(mark),
                ..Default::default()
            },
        )]);
    }
    div()
        .flex()
        .min_h(px(ROW_HEIGHT))
        .border_l_2()
        .border_color(accent)
        .when_some(bg, |d, bg| d.bg(bg))
        .child(
            div()
                .w(px(44.))
                .flex_none()
                .pr(px(8.))
                .flex()
                .justify_end()
                .text_color(alpha(theme::muted_foreground(), 0.8))
                .child(number.map(|n| n.to_string()).unwrap_or_default()),
        )
        .child(
            div()
                .w(px(14.))
                .flex_none()
                .text_color(accent)
                .child(marker),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .pr(px(10.))
                .text_color(rgb(if plain {
                    theme::secondary_foreground()
                } else {
                    theme::foreground()
                }))
                .child(styled),
        )
}

/// The changed span of each line that was edited in place, by line index.
fn spans(hunk: &Hunk) -> HashMap<usize, Range<usize>> {
    let mut spans = HashMap::new();
    for (removed, added) in diff_review::edit_pairs(&hunk.lines) {
        if let Some((old, new)) =
            diff_review::changed_span(&hunk.lines[removed].text, &hunk.lines[added].text)
        {
            spans.insert(removed, old);
            spans.insert(added, new);
        }
    }
    spans
}

fn unified_lines(hunk: &Hunk) -> Div {
    let spans = spans(hunk);
    let mut out = code_box();
    for (index, line) in hunk.lines.iter().enumerate() {
        let number = if line.kind == LineKind::Removed {
            line.old
        } else {
            line.new
        };
        out = out.child(diff_row(number, line, spans.get(&index).cloned(), false));
    }
    out
}

fn split_lines(hunk: &Hunk) -> Div {
    let mut out = code_box();
    for (left, right) in diff_review::split_rows(&hunk.lines) {
        let span = match (left, right) {
            (Some(old), Some(new)) if old.kind == LineKind::Removed => {
                diff_review::changed_span(&old.text, &new.text)
            }
            _ => None,
        };
        let half = |line: Option<&HunkLine>, number: Option<u32>, span: Option<Range<usize>>| {
            div().flex_1().min_w_0().map(|d| match line {
                Some(line) => d.child(diff_row(number, line, span, false)),
                None => d
                    .min_h(px(ROW_HEIGHT))
                    .bg(alpha(theme::muted_foreground(), 0.05)),
            })
        };
        out = out.child(
            div()
                .flex()
                .child(half(
                    left,
                    left.and_then(|l| l.old),
                    span.clone().map(|s| s.0),
                ))
                .child(div().w(px(1.)).flex_none().bg(rgb(theme::soft_border())))
                .child(half(right, right.and_then(|l| l.new), span.map(|s| s.1))),
        );
    }
    out
}

/// The text a decided hunk leaves behind: without `dropped` lines, uncoloured.
fn kept_lines(hunk: &Hunk, dropped: LineKind) -> Div {
    let mut out = code_box();
    for line in hunk.lines.iter().filter(|line| line.kind != dropped) {
        let number = if dropped == LineKind::Removed {
            line.new
        } else {
            line.old
        };
        out = out.child(diff_row(number, line, None, true));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot(diff: &str) -> zest_core::WorkspaceChangeSet {
        let mut snapshot = zest_core::WorkspaceChangeSet::empty("git");
        snapshot.diff = diff.to_string();
        snapshot
    }

    const DIFF: &str = concat!(
        "diff --git a/a.txt b/a.txt\n--- a/a.txt\n+++ b/a.txt\n",
        "@@ -1 +1 @@\n-one\n+uno\n",
        "@@ -9 +9 @@\n-nine\n+nueve\n",
        "diff --git a/b.txt b/b.txt\n--- a/b.txt\n+++ b/b.txt\n",
        "@@ -1 +1 @@\n-two\n+dos\n",
        "diff --git a/.env b/.env\n@@ sensitive file omitted @@\n",
    );

    fn loaded() -> (Review, Vec<String>, Vec<String>) {
        let mut review = Review::default();
        review.load(&snapshot(DIFF));
        let a = review.hunk_ids("a.txt");
        let b = review.hunk_ids("b.txt");
        (review, a, b)
    }

    #[::core::prelude::v1::test]
    fn a_verdict_moves_focus_to_the_next_undecided_hunk() {
        let (mut review, a, b) = loaded();
        assert_eq!(
            review.files.len(),
            2,
            "a redacted file has nothing to review"
        );
        assert_eq!(review.tally(None), (0, 0, 3));

        review.decide_focused(Some(Verdict::Accept), None);
        assert_eq!(review.verdicts.get(&a[0]), Some(&Verdict::Accept));
        assert_eq!(review.focused.as_deref(), Some(a[1].as_str()));

        review.set(&b[0], Some(Verdict::Reject), None);
        assert_eq!(
            review.focused.as_deref(),
            Some(a[1].as_str()),
            "wraps to the top"
        );
        review.decide_focused(Some(Verdict::Reject), None);
        assert_eq!(review.tally(None), (1, 2, 0));
        assert_eq!(
            review.focused.as_deref(),
            Some(a[1].as_str()),
            "stays once all are decided"
        );

        review.decide_focused(None, None);
        assert_eq!(review.tally(None), (1, 1, 1));
        assert_eq!(
            review.rejected_by_file(None),
            vec![("b.txt".to_string(), vec![b[0].clone()])]
        );
        // With a.txt selected, b.txt's rejection is kept but neither counted nor reverted.
        assert_eq!(review.tally(Some("a.txt")), (1, 0, 1));
        assert!(review.rejected_by_file(Some("a.txt")).is_empty());
    }

    #[::core::prelude::v1::test]
    fn a_selected_file_limits_moves_and_bulk_verdicts() {
        let (mut review, a, b) = loaded();
        review.decide_rest(Verdict::Reject, Some("b.txt"));
        assert_eq!(review.tally(None), (0, 1, 2));
        review.step(true, Some("a.txt"));
        assert_eq!(review.focused.as_deref(), Some(a[0].as_str()));
        review.step(true, Some("a.txt"));
        review.step(true, Some("a.txt"));
        assert_eq!(
            review.focused.as_deref(),
            Some(a[1].as_str()),
            "stops at the last hunk"
        );
        review.step(false, Some("a.txt"));
        assert_eq!(review.focused.as_deref(), Some(a[0].as_str()));
        // A hunk outside the selected file cannot be decided from it.
        review.set(&b[0], None, Some("a.txt"));
        assert_eq!(review.verdicts.get(&b[0]), Some(&Verdict::Reject));
    }

    #[::core::prelude::v1::test]
    fn a_reload_keeps_verdicts_of_unchanged_hunks_only() {
        let (mut review, a, b) = loaded();
        review.set(&a[0], Some(Verdict::Accept), None);
        review.set(&a[1], Some(Verdict::Reject), None);
        review.set(&b[0], Some(Verdict::Accept), None);
        // The rejected hunk was reverted and b.txt was edited again.
        let after = concat!(
            "diff --git a/a.txt b/a.txt\n--- a/a.txt\n+++ b/a.txt\n",
            "@@ -1 +1 @@\n-one\n+uno\n",
            "diff --git a/b.txt b/b.txt\n--- a/b.txt\n+++ b/b.txt\n",
            "@@ -1 +1 @@\n-two\n+zwei\n",
        );
        review.load(&snapshot(after));
        assert_eq!(review.tally(None), (1, 0, 1));
        assert_eq!(review.verdicts.get(&a[0]), Some(&Verdict::Accept));
        assert!(review.rejected_by_file(None).is_empty());
    }

    #[::core::prelude::v1::test]
    fn lines_label_uses_the_new_side_unless_a_hunk_only_removes() {
        let file = diff_review::parse_file_patch(
            "f",
            "diff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -12,5 +12,5 @@\n a\n-b\n+B\n c\n d\n e\n@@ -40,2 +39,0 @@\n-x\n-y\n",
        );
        assert_eq!(lines_label(&file.hunks[0]), "Lines 12–16");
        assert_eq!(lines_label(&file.hunks[1]), "Lines 40–41");
        assert_eq!(lines_spoken(&file.hunks[0]), "lines 12 to 16");
    }
}
