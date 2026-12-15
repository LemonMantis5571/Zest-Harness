//! Multi-line composer: soft wrap, grapheme movement, selection, clipboard (text + image),
//! IME through `EntityInputHandler`. Built on `StyledText` so wrapping and hit-testing come
//! from GPUI's own text layout instead of hand-rolled line breaking.

use crate::view::{fg, MONO, muted, sans, sel_bg};
use gpui::prelude::*;
use gpui::*;
use std::ops::Range;
use std::sync::Arc;
use std::time::Duration;
use unicode_segmentation::UnicodeSegmentation;

const MESSAGE_HINT: &str = "Ask about this project — / for commands, @ for files, paste or attach";
const CARET_BLINK_INTERVAL: Duration = Duration::from_millis(530);
const MAX_PROMPT_HISTORY: usize = 50;
const MAX_UNDO_STEPS: usize = 100;

actions!(
    zest_spike,
    [
        Send, SendSteer, Newline, Backspace, Delete, DeleteWordBack, DeleteWordForward,
        Left, Right, WordLeft, WordRight, Up, Down,
        SelectLeft, SelectRight, SelectWordLeft, SelectWordRight, SelectUp, SelectDown,
        SelectAll, Home, End, CopySel, CutSel, PasteSel, UndoEdit, RedoEdit, TabComplete,
        Stop, ShowCharacterPalette, Quit,
    ]
);

pub fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("enter", Send, Some("Composer")),
        KeyBinding::new("ctrl-enter", SendSteer, Some("Composer")),
        KeyBinding::new("cmd-enter", SendSteer, Some("Composer")),
        KeyBinding::new("shift-enter", Newline, Some("Composer")),
        KeyBinding::new("tab", TabComplete, Some("Composer")),
        KeyBinding::new("backspace", Backspace, Some("Composer")),
        KeyBinding::new("delete", Delete, Some("Composer")),
        KeyBinding::new("ctrl-backspace", DeleteWordBack, Some("Composer")),
        KeyBinding::new("alt-backspace", DeleteWordBack, Some("Composer")),
        KeyBinding::new("ctrl-delete", DeleteWordForward, Some("Composer")),
        KeyBinding::new("alt-delete", DeleteWordForward, Some("Composer")),
        KeyBinding::new("left", Left, Some("Composer")),
        KeyBinding::new("right", Right, Some("Composer")),
        KeyBinding::new("ctrl-left", WordLeft, Some("Composer")),
        KeyBinding::new("alt-left", WordLeft, Some("Composer")),
        KeyBinding::new("ctrl-right", WordRight, Some("Composer")),
        KeyBinding::new("alt-right", WordRight, Some("Composer")),
        KeyBinding::new("up", Up, Some("Composer")),
        KeyBinding::new("down", Down, Some("Composer")),
        KeyBinding::new("shift-left", SelectLeft, Some("Composer")),
        KeyBinding::new("shift-right", SelectRight, Some("Composer")),
        KeyBinding::new("ctrl-shift-left", SelectWordLeft, Some("Composer")),
        KeyBinding::new("alt-shift-left", SelectWordLeft, Some("Composer")),
        KeyBinding::new("ctrl-shift-right", SelectWordRight, Some("Composer")),
        KeyBinding::new("alt-shift-right", SelectWordRight, Some("Composer")),
        KeyBinding::new("shift-up", SelectUp, Some("Composer")),
        KeyBinding::new("shift-down", SelectDown, Some("Composer")),
        KeyBinding::new("ctrl-a", SelectAll, Some("Composer")),
        KeyBinding::new("cmd-a", SelectAll, Some("Composer")),
        KeyBinding::new("home", Home, Some("Composer")),
        KeyBinding::new("end", End, Some("Composer")),
        KeyBinding::new("ctrl-c", CopySel, Some("Composer")),
        KeyBinding::new("cmd-c", CopySel, Some("Composer")),
        KeyBinding::new("ctrl-x", CutSel, Some("Composer")),
        KeyBinding::new("cmd-x", CutSel, Some("Composer")),
        KeyBinding::new("ctrl-v", PasteSel, Some("Composer")),
        KeyBinding::new("cmd-v", PasteSel, Some("Composer")),
        KeyBinding::new("ctrl-z", UndoEdit, Some("Composer")),
        KeyBinding::new("cmd-z", UndoEdit, Some("Composer")),
        KeyBinding::new("ctrl-y", RedoEdit, Some("Composer")),
        KeyBinding::new("ctrl-shift-z", RedoEdit, Some("Composer")),
        KeyBinding::new("cmd-shift-z", RedoEdit, Some("Composer")),
        KeyBinding::new("escape", Stop, Some("Composer")),
        KeyBinding::new("ctrl-c", CopySel, Some("Chat")),
        KeyBinding::new("cmd-c", CopySel, Some("Chat")),
        KeyBinding::new("ctrl-.", ShowCharacterPalette, Some("Composer")),
    ]);
}

fn ime_log(msg: String) {
    if std::env::var_os("ZEST_IME_TRACE").is_some() {
        println!("IME {msg}");
    }
}

pub enum ComposerEvent {
    Send { text: String, images: Vec<Arc<Image>> },
    Steer { text: String, images: Vec<Arc<Image>> },
    PasteFiles(Vec<std::path::PathBuf>),
    Stop,
    /// Up (-1) or Down (+1) in a field that drives a list (`list_nav`).
    Navigate(i32),
    /// Up (-1) or Down (+1) in an active slash/mention autocomplete popup.
    PopupNav(i32),
    /// Enter or Tab while an autocomplete popup is open.
    PopupAccept,
    /// Escape while an autocomplete popup is open.
    PopupDismiss,
}

pub struct Composer {
    pub multiline_field: bool,
    /// Up and Down move a selection in a list (emitting `Navigate`) instead of the caret.
    pub list_nav: bool,
    /// Set by the owner when a `/` or `@` autocomplete popup is visible so Up/Down/Tab/Enter/Esc drive it.
    pub popup_active: bool,
    pub placeholder: &'static str,
    pub has_files: bool,
    pub focus: FocusHandle,
    pub text: String,
    pub sel: Range<usize>,
    pub reversed: bool,
    pub marked: Option<Range<usize>>,
    layout: Option<TextLayout>,
    bounds: Option<Bounds<Pixels>>,
    dragging: bool,
    caret_blink_on: bool,
    caret_blink_epoch: u64,
    caret_blink_task: Option<Task<()>>,
    pub images: Vec<Arc<Image>>,
    /// Recently sent prompts in chronological order for ArrowUp/ArrowDown recall.
    pub history: Vec<String>,
    history_cursor: Option<usize>,
    history_draft: String,
    undo_stack: Vec<(String, Range<usize>)>,
    redo_stack: Vec<(String, Range<usize>)>,
    /// Trace of what the platform asked of the input handler, for the IME report.
    pub trace: Vec<String>,
}

impl EventEmitter<ComposerEvent> for Composer {}

impl Composer {
    pub fn new(cx: &mut Context<Self>) -> Self {
        Self {
            multiline_field: false,
            list_nav: false,
            popup_active: false,
            has_files: false,
            placeholder: MESSAGE_HINT,
            focus: cx.focus_handle(),
            text: String::new(),
            sel: 0..0,
            reversed: false,
            marked: None,
            layout: None,
            bounds: None,
            dragging: false,
            caret_blink_on: true,
            caret_blink_epoch: 0,
            caret_blink_task: None,
            images: vec![],
            history: vec![],
            history_cursor: None,
            history_draft: String::new(),
            undo_stack: vec![],
            redo_stack: vec![],
            trace: vec![],
        }
    }

    fn push_undo_snapshot(&mut self) {
        let state = (self.text.clone(), self.sel.clone());
        if self.undo_stack.last().is_some_and(|prev| prev.0 == state.0) {
            return;
        }
        self.undo_stack.push(state);
        if self.undo_stack.len() > MAX_UNDO_STEPS {
            let excess = self.undo_stack.len() - MAX_UNDO_STEPS;
            self.undo_stack.drain(..excess);
        }
        self.redo_stack.clear();
    }

    pub fn undo(&mut self) -> bool {
        let Some((prev_text, prev_sel)) = self.undo_stack.pop() else {
            return false;
        };
        self.redo_stack.push((self.text.clone(), self.sel.clone()));
        self.text = prev_text;
        let len = self.text.len();
        self.sel = prev_sel.start.min(len)..prev_sel.end.min(len);
        self.reversed = false;
        self.marked = None;
        self.history_cursor = None;
        self.reset_caret_blink();
        true
    }

    pub fn redo(&mut self) -> bool {
        let Some((next_text, next_sel)) = self.redo_stack.pop() else {
            return false;
        };
        self.undo_stack.push((self.text.clone(), self.sel.clone()));
        self.text = next_text;
        let len = self.text.len();
        self.sel = next_sel.start.min(len)..next_sel.end.min(len);
        self.reversed = false;
        self.marked = None;
        self.history_cursor = None;
        self.reset_caret_blink();
        true
    }

    /// Appends a prompt to the in-memory recall history, deduplicating consecutive repeats.
    pub fn push_history(&mut self, text: &str) {
        let trimmed = text.trim();
        self.history_cursor = None;
        self.history_draft.clear();
        if trimmed.is_empty() {
            return;
        }
        if self.history.last().is_some_and(|last| last == trimmed) {
            return;
        }
        self.history.push(trimmed.to_string());
        if self.history.len() > MAX_PROMPT_HISTORY {
            let excess = self.history.len() - MAX_PROMPT_HISTORY;
            self.history.drain(..excess);
        }
    }

    /// Steps backward in prompt history when the caret is on the first line and the draft is
    /// empty (or already browsing history). Returns `true` when the text changed.
    pub fn recall_history_up(&mut self) -> bool {
        if self.multiline_field || self.list_nav || self.history.is_empty() {
            return false;
        }
        let cursor = self.cursor().min(self.text.len());
        if self.text[..cursor].contains('\n') {
            return false;
        }
        if !self.text.is_empty() && self.history_cursor.is_none() {
            return false;
        }
        let next = match self.history_cursor {
            None => {
                self.history_draft = self.text.clone();
                self.history.len() - 1
            }
            Some(idx) => idx.saturating_sub(1),
        };
        self.history_cursor = Some(next);
        self.text = self.history[next].clone();
        self.sel = self.text.len()..self.text.len();
        self.reversed = false;
        self.marked = None;
        self.reset_caret_blink();
        true
    }

    /// Steps forward in prompt history when browsing history and the caret is on the last line.
    /// Restores the saved draft when stepping past the newest entry.
    pub fn recall_history_down(&mut self) -> bool {
        let Some(idx) = self.history_cursor else {
            return false;
        };
        let cursor = self.cursor().min(self.text.len());
        if self.text[cursor..].contains('\n') {
            return false;
        }
        if idx + 1 < self.history.len() {
            let next = idx + 1;
            self.history_cursor = Some(next);
            self.text = self.history[next].clone();
        } else {
            self.history_cursor = None;
            self.text = std::mem::take(&mut self.history_draft);
        }
        self.sel = self.text.len()..self.text.len();
        self.reversed = false;
        self.marked = None;
        self.reset_caret_blink();
        true
    }

    /// Keeps the caret solid right after typing or cursor movement and restarts
    /// the blink cycle on the next render.
    fn reset_caret_blink(&mut self) {
        self.caret_blink_on = true;
        self.caret_blink_epoch = self.caret_blink_epoch.wrapping_add(1);
        self.caret_blink_task = None;
    }

    /// Runs the 530 ms blink timer only while the caret is active and visible;
    /// drops the task immediately on blur, selection, window deactivation, or reduced motion.
    fn sync_caret_blink(&mut self, active: bool, window: &Window, cx: &mut Context<Self>) {
        if !active {
            if self.caret_blink_task.is_some() || !self.caret_blink_on {
                self.caret_blink_task = None;
                self.caret_blink_on = true;
                self.caret_blink_epoch = self.caret_blink_epoch.wrapping_add(1);
            }
            return;
        }
        if self.caret_blink_task.is_some() {
            return;
        }
        let epoch = self.caret_blink_epoch;
        self.caret_blink_task = Some(cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor().timer(CARET_BLINK_INTERVAL).await;
                let keep_going = this
                    .update_in(cx, |c, window, cx| {
                        let still_active = c.caret_blink_epoch == epoch
                            && c.focus.is_focused(window)
                            && window.is_window_active()
                            && c.sel.is_empty()
                            && !cx.reduce_motion();
                        if !still_active {
                            c.caret_blink_on = true;
                            c.caret_blink_task = None;
                            return false;
                        }
                        c.caret_blink_on = !c.caret_blink_on;
                        cx.notify();
                        true
                    })
                    .unwrap_or(false);
                if !keep_going {
                    break;
                }
            }
        }));
    }

    /// (visual lines, laid-out height in px) from the last paint.
    pub fn debug(&self) -> (usize, f32) {
        let lines = self
            .layout
            .as_ref()
            .map(|l| l.line_layouts().iter().map(|ll| 1 + ll.wrap_boundaries().len()).sum())
            .unwrap_or(0);
        (lines, self.bounds.map(|b| b.size.height.as_f32()).unwrap_or(0.))
    }

    pub fn bounds(&self) -> Option<Bounds<Pixels>> {
        self.bounds
    }

    pub fn cursor(&self) -> usize {
        if self.reversed { self.sel.start } else { self.sel.end }
    }

    fn move_to(&mut self, i: usize, window: &Window, cx: &mut Context<Self>) {
        self.sel = i..i;
        self.reversed = false;
        self.reset_caret_blink();
        window.notify_text_selection_changed(&self.focus);
        cx.notify();
    }

    fn select_to(&mut self, i: usize, window: &Window, cx: &mut Context<Self>) {
        if self.reversed { self.sel.start = i } else { self.sel.end = i }
        if self.sel.end < self.sel.start {
            self.reversed = !self.reversed;
            self.sel = self.sel.end..self.sel.start;
        }
        self.reset_caret_blink();
        window.notify_text_selection_changed(&self.focus);
        cx.notify();
    }

    fn prev(&self, i: usize) -> usize {
        self.text.grapheme_indices(true).rev().find_map(|(ix, _)| (ix < i).then_some(ix)).unwrap_or(0)
    }

    fn next(&self, i: usize) -> usize {
        self.text.grapheme_indices(true).find_map(|(ix, _)| (ix > i).then_some(ix)).unwrap_or(self.text.len())
    }

    fn is_word_char(c: char) -> bool {
        c.is_alphanumeric() || c == '_'
    }

    /// Moves one word left from byte offset `i`, stopping cleanly at newlines and word/punctuation transitions.
    pub fn prev_word(&self, i: usize) -> usize {
        let mut at = i.min(self.text.len());
        while at > 0 && !self.text.is_char_boundary(at) {
            at -= 1;
        }
        if at == 0 {
            return 0;
        }
        let before = &self.text[..at];
        let mut iter = before.char_indices().rev().peekable();
        // If immediately after a newline, cross only that newline.
        if let Some(&(idx, '\n')) = iter.peek() {
            return idx;
        }
        // Skip horizontal whitespace.
        while let Some(&(_, ch)) = iter.peek() {
            if ch == '\n' || !ch.is_whitespace() {
                break;
            }
            iter.next();
        }
        let Some((last_idx, first_non_ws)) = iter.peek().copied() else {
            return 0;
        };
        if first_non_ws == '\n' {
            return last_idx + 1;
        }
        let target_word = Self::is_word_char(first_non_ws);
        let mut start = last_idx;
        while let Some((idx, ch)) = iter.next() {
            if ch == '\n' || ch.is_whitespace() || Self::is_word_char(ch) != target_word {
                break;
            }
            start = idx;
        }
        start
    }

    /// Moves one word right from byte offset `i`, stopping cleanly at newlines and word/punctuation transitions.
    pub fn next_word(&self, i: usize) -> usize {
        let mut at = i.min(self.text.len());
        while at < self.text.len() && !self.text.is_char_boundary(at) {
            at += 1;
        }
        if at >= self.text.len() {
            return self.text.len();
        }
        let after = &self.text[at..];
        let mut iter = after.char_indices().peekable();
        if let Some(&(_, '\n')) = iter.peek() {
            return at + 1;
        }
        // Skip leading horizontal whitespace.
        while let Some(&(_, ch)) = iter.peek() {
            if ch == '\n' || !ch.is_whitespace() {
                break;
            }
            iter.next();
        }
        let Some((rel, first_non_ws)) = iter.peek().copied() else {
            return self.text.len();
        };
        if first_non_ws == '\n' {
            return at + rel;
        }
        let target_word = Self::is_word_char(first_non_ws);
        let mut end = at + rel;
        for (idx, ch) in iter {
            if ch == '\n' || ch.is_whitespace() || Self::is_word_char(ch) != target_word {
                break;
            }
            end = at + idx + ch.len_utf8();
        }
        end
    }

    /// Selects the word (or contiguous non-whitespace run) surrounding byte offset `i` for double-click.
    pub fn word_range_at(&self, i: usize) -> Range<usize> {
        let len = self.text.len();
        if len == 0 {
            return 0..0;
        }
        let mut at = i.min(len);
        while at > 0 && !self.text.is_char_boundary(at) {
            at -= 1;
        }
        if at == len {
            at = self.prev(len);
        }
        let Some(ch) = self.text[at..].chars().next() else {
            return at..at;
        };
        let kind = if ch == '\n' {
            return at..at + 1;
        } else if ch.is_whitespace() {
            0u8
        } else if Self::is_word_char(ch) {
            1u8
        } else {
            2u8
        };
        let matches_kind = |c: char| -> bool {
            if c == '\n' {
                return false;
            }
            match kind {
                0 => c.is_whitespace(),
                1 => Self::is_word_char(c),
                _ => !c.is_whitespace() && !Self::is_word_char(c),
            }
        };
        let mut start = at;
        for (idx, c) in self.text[..at].char_indices().rev() {
            if !matches_kind(c) {
                break;
            }
            start = idx;
        }
        let mut end = at + ch.len_utf8();
        for (idx, c) in self.text[end..].char_indices() {
            if !matches_kind(c) {
                break;
            }
            end += c.len_utf8();
            let _ = idx;
        }
        start..end
    }

    /// One visual line up/down using the laid-out text.
    fn vertical(&self, i: usize, dir: f32) -> usize {
        let (Some(l), true) = (self.layout.as_ref(), self.layout.is_some()) else { return i };
        let Some(p) = l.position_for_index(i) else { return i };
        let target = point(p.x, p.y + l.line_height() * dir + l.line_height() * 0.5);
        match l.index_for_position(target) {
            Ok(ix) | Err(ix) => ix.min(self.text.len()),
        }
    }

    fn line_start(&self, i: usize) -> usize {
        self.text[..i].rfind('\n').map(|p| p + 1).unwrap_or(0)
    }
    fn line_end(&self, i: usize) -> usize {
        self.text[i..].find('\n').map(|p| i + p).unwrap_or(self.text.len())
    }

    fn insert(&mut self, new: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.replace_text_in_range(None, new, window, cx);
    }

    /// Sends the draft, as Enter does. Used by the chat's send button.
    pub fn send(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.do_send(&Send, window, cx);
    }

    /// The chat composer sits inside the chat's own card; other fields draw as inputs.
    fn is_chat(&self) -> bool {
        self.placeholder == MESSAGE_HINT
    }

    fn do_send(&mut self, _: &Send, window: &mut Window, cx: &mut Context<Self>) {
        // IME consumes Enter while composing; this guards the synthetic-key path too.
        if self.marked.is_some() {
            return;
        }
        if self.popup_active {
            cx.emit(ComposerEvent::PopupAccept);
            return;
        }
        if self.multiline_field {
            self.insert("\n", window, cx);
            return;
        }
        let text = self.text.trim().to_string();
        if self.list_nav {
            // Enter picks the list's selection, which the owner finds from the text, so the
            // text stays put; an empty search still has a selection to pick.
            cx.emit(ComposerEvent::Send { text, images: Vec::new() });
            return;
        }
        if text.is_empty() && self.images.is_empty() && !self.has_files {
            return;
        }
        let images = std::mem::take(&mut self.images);
        self.push_history(&text);
        self.undo_stack.clear();
        self.redo_stack.clear();
        cx.emit(ComposerEvent::Send { text, images });
        self.text.clear();
        self.sel = 0..0;
        self.reset_caret_blink();
        window.notify_text_input_changed(&self.focus);
        cx.notify();
    }

    fn do_steer(&mut self, _: &SendSteer, window: &mut Window, cx: &mut Context<Self>) {
        if self.marked.is_some() {
            return;
        }
        let text = self.text.trim().to_string();
        if text.is_empty() && self.images.is_empty() && !self.has_files {
            return;
        }
        let images = std::mem::take(&mut self.images);
        self.push_history(&text);
        self.undo_stack.clear();
        self.redo_stack.clear();
        cx.emit(ComposerEvent::Steer { text, images });
        self.text.clear();
        self.sel = 0..0;
        self.reset_caret_blink();
        window.notify_text_input_changed(&self.focus);
        cx.notify();
    }

    fn tab_complete(&mut self, _: &TabComplete, _window: &mut Window, cx: &mut Context<Self>) {
        if self.popup_active {
            cx.emit(ComposerEvent::PopupAccept);
        } else {
            cx.propagate();
        }
    }

    fn newline(&mut self, _: &Newline, window: &mut Window, cx: &mut Context<Self>) {
        self.insert("\n", window, cx);
    }

    fn backspace(&mut self, _: &Backspace, window: &mut Window, cx: &mut Context<Self>) {
        if self.sel.is_empty() {
            let p = self.prev(self.cursor());
            self.select_to(p, window, cx);
        }
        self.insert("", window, cx);
    }

    fn delete(&mut self, _: &Delete, window: &mut Window, cx: &mut Context<Self>) {
        if self.sel.is_empty() {
            let n = self.next(self.cursor());
            self.select_to(n, window, cx);
        }
        self.insert("", window, cx);
    }

    fn delete_word_back(&mut self, _: &DeleteWordBack, window: &mut Window, cx: &mut Context<Self>) {
        if self.sel.is_empty() {
            let p = self.prev_word(self.cursor());
            self.select_to(p, window, cx);
        }
        self.insert("", window, cx);
    }

    fn delete_word_forward(&mut self, _: &DeleteWordForward, window: &mut Window, cx: &mut Context<Self>) {
        if self.sel.is_empty() {
            let n = self.next_word(self.cursor());
            self.select_to(n, window, cx);
        }
        self.insert("", window, cx);
    }

    fn left(&mut self, _: &Left, w: &mut Window, cx: &mut Context<Self>) {
        let t = if self.sel.is_empty() { self.prev(self.cursor()) } else { self.sel.start };
        self.move_to(t, w, cx);
    }
    fn right(&mut self, _: &Right, w: &mut Window, cx: &mut Context<Self>) {
        let t = if self.sel.is_empty() { self.next(self.sel.end) } else { self.sel.end };
        self.move_to(t, w, cx);
    }
    fn word_left(&mut self, _: &WordLeft, w: &mut Window, cx: &mut Context<Self>) {
        let t = self.prev_word(self.cursor());
        self.move_to(t, w, cx);
    }
    fn word_right(&mut self, _: &WordRight, w: &mut Window, cx: &mut Context<Self>) {
        let t = self.next_word(self.cursor());
        self.move_to(t, w, cx);
    }
    fn up(&mut self, _: &Up, w: &mut Window, cx: &mut Context<Self>) {
        if self.popup_active {
            cx.emit(ComposerEvent::PopupNav(-1));
            return;
        }
        if self.list_nav {
            cx.emit(ComposerEvent::Navigate(-1));
            return;
        }
        if self.recall_history_up() {
            w.notify_text_input_changed(&self.focus);
            cx.notify();
            return;
        }
        let t = self.vertical(self.cursor(), -1.);
        self.move_to(t, w, cx);
    }
    fn down(&mut self, _: &Down, w: &mut Window, cx: &mut Context<Self>) {
        if self.popup_active {
            cx.emit(ComposerEvent::PopupNav(1));
            return;
        }
        if self.list_nav {
            cx.emit(ComposerEvent::Navigate(1));
            return;
        }
        if self.recall_history_down() {
            w.notify_text_input_changed(&self.focus);
            cx.notify();
            return;
        }
        let t = self.vertical(self.cursor(), 1.);
        self.move_to(t, w, cx);
    }
    fn select_left(&mut self, _: &SelectLeft, w: &mut Window, cx: &mut Context<Self>) {
        let t = self.prev(self.cursor());
        self.select_to(t, w, cx);
    }
    fn select_right(&mut self, _: &SelectRight, w: &mut Window, cx: &mut Context<Self>) {
        let t = self.next(self.cursor());
        self.select_to(t, w, cx);
    }
    fn select_word_left(&mut self, _: &SelectWordLeft, w: &mut Window, cx: &mut Context<Self>) {
        let t = self.prev_word(self.cursor());
        self.select_to(t, w, cx);
    }
    fn select_word_right(&mut self, _: &SelectWordRight, w: &mut Window, cx: &mut Context<Self>) {
        let t = self.next_word(self.cursor());
        self.select_to(t, w, cx);
    }
    fn undo_edit(&mut self, _: &UndoEdit, w: &mut Window, cx: &mut Context<Self>) {
        if self.undo() {
            w.notify_text_input_changed(&self.focus);
            cx.notify();
        }
    }
    fn redo_edit(&mut self, _: &RedoEdit, w: &mut Window, cx: &mut Context<Self>) {
        if self.redo() {
            w.notify_text_input_changed(&self.focus);
            cx.notify();
        }
    }
    fn select_up(&mut self, _: &SelectUp, w: &mut Window, cx: &mut Context<Self>) {
        let t = self.vertical(self.cursor(), -1.);
        self.select_to(t, w, cx);
    }
    fn select_down(&mut self, _: &SelectDown, w: &mut Window, cx: &mut Context<Self>) {
        let t = self.vertical(self.cursor(), 1.);
        self.select_to(t, w, cx);
    }
    fn select_all(&mut self, _: &SelectAll, w: &mut Window, cx: &mut Context<Self>) {
        self.move_to(0, w, cx);
        self.select_to(self.text.len(), w, cx);
    }
    fn home(&mut self, _: &Home, w: &mut Window, cx: &mut Context<Self>) {
        let t = self.line_start(self.cursor());
        self.move_to(t, w, cx);
    }
    fn end(&mut self, _: &End, w: &mut Window, cx: &mut Context<Self>) {
        let t = self.line_end(self.cursor());
        self.move_to(t, w, cx);
    }

    fn copy(&mut self, _: &CopySel, _w: &mut Window, cx: &mut Context<Self>) {
        if self.sel.is_empty() {
            cx.propagate();
            return;
        }
        cx.write_to_clipboard(ClipboardItem::new_string(self.text[self.sel.clone()].to_string()));
    }
    fn cut(&mut self, _: &CutSel, w: &mut Window, cx: &mut Context<Self>) {
        if !self.sel.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(self.text[self.sel.clone()].to_string()));
            self.insert("", w, cx);
        }
    }
    fn paste(&mut self, _: &PasteSel, w: &mut Window, cx: &mut Context<Self>) {
        let Some(item) = cx.read_from_clipboard() else { return };
        let mut summary = vec![];
        for e in item.entries() {
            match e {
                ClipboardEntry::String(s) => {
                    summary.push(format!("text({}b)", s.text().len()));
                    let t = s.text().replace("\r\n", "\n").replace('\r', "\n");
                    self.insert(&t, w, cx);
                }
                ClipboardEntry::Image(img) => {
                    if self.multiline_field { continue; }
                    summary.push(format!("image({:?},{}b)", img.format, img.bytes().len()));
                    self.images.push(Arc::new(img.clone()));
                }
                ClipboardEntry::ExternalPaths(p) => {
                    if self.multiline_field { continue; }
                    let paths = p.paths().to_vec();
                    summary.push(format!("paths({})", paths.len()));
                    if !paths.is_empty() {
                        cx.emit(ComposerEvent::PasteFiles(paths));
                    }
                }
            }
        }
        self.trace.push(format!("paste: {}", summary.join(" + ")));
        cx.notify();
    }
    fn palette(&mut self, _: &ShowCharacterPalette, w: &mut Window, _cx: &mut Context<Self>) {
        w.show_character_palette();
    }
    fn stop(&mut self, _: &Stop, _w: &mut Window, cx: &mut Context<Self>) {
        if self.popup_active {
            cx.emit(ComposerEvent::PopupDismiss);
        } else {
            cx.emit(ComposerEvent::Stop);
        }
    }

    fn index_at(&self, p: Point<Pixels>) -> usize {
        match &self.layout {
            Some(l) if !self.text.is_empty() => match l.index_for_position(p) {
                Ok(i) | Err(i) => i.min(self.text.len()),
            },
            _ => 0,
        }
    }

    // ---- UTF-16 <-> UTF-8 (the platform IME speaks UTF-16) ----
    fn off_from_u16(&self, off: usize) -> usize {
        let (mut u8o, mut u16c) = (0, 0);
        for ch in self.text.chars() {
            if u16c >= off {
                break;
            }
            u16c += ch.len_utf16();
            u8o += ch.len_utf8();
        }
        u8o
    }
    fn off_to_u16(&self, off: usize) -> usize {
        let (mut u16o, mut u8c) = (0, 0);
        for ch in self.text.chars() {
            if u8c >= off {
                break;
            }
            u8c += ch.len_utf8();
            u16o += ch.len_utf16();
        }
        u16o
    }
    fn range_to_u16(&self, r: &Range<usize>) -> Range<usize> {
        self.off_to_u16(r.start)..self.off_to_u16(r.end)
    }
    fn range_from_u16(&self, r: &Range<usize>) -> Range<usize> {
        self.off_from_u16(r.start)..self.off_from_u16(r.end)
    }
}

impl EntityInputHandler for Composer {
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        actual: &mut Option<Range<usize>>,
        _w: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        let r = self.range_from_u16(&range);
        actual.replace(self.range_to_u16(&r));
        Some(self.text[r].to_string())
    }

    fn selected_text_range(&mut self, _ignore: bool, _w: &mut Window, _cx: &mut Context<Self>) -> Option<UTF16Selection> {
        Some(UTF16Selection { range: self.range_to_u16(&self.sel), reversed: self.reversed })
    }

    fn marked_text_range(&self, _w: &mut Window, _cx: &mut Context<Self>) -> Option<Range<usize>> {
        self.marked.as_ref().map(|r| self.range_to_u16(r))
    }

    fn unmark_text(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        ime_log("unmark_text".into());
        self.trace.push("unmark".into());
        self.marked = None;
        self.reset_caret_blink();
        w.notify_text_input_changed(&self.focus);
        cx.notify();
    }

    fn replace_text_in_range(&mut self, range: Option<Range<usize>>, new: &str, w: &mut Window, cx: &mut Context<Self>) {
        let r = range
            .as_ref()
            .map(|r| self.range_from_u16(r))
            .or(self.marked.clone())
            .unwrap_or(self.sel.clone());
        ime_log(format!("replace_text_in_range range16={range:?} new={new:?} marked={:?}", self.marked));
        if !new.is_empty() && new.chars().any(|c| !c.is_ascii() || c.is_control()) {
            self.trace.push(format!("commit {new:?} over {r:?}"));
        }
        self.push_undo_snapshot();
        self.text.replace_range(r.clone(), new);
        let end = r.start + new.len();
        self.sel = end..end;
        self.reversed = false;
        self.marked = None;
        self.history_cursor = None;
        self.history_draft.clear();
        self.reset_caret_blink();
        w.notify_text_input_changed(&self.focus);
        cx.notify();
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        new: &str,
        new_sel: Option<Range<usize>>,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let r = range
            .as_ref()
            .map(|r| self.range_from_u16(r))
            .or(self.marked.clone())
            .unwrap_or(self.sel.clone());
        ime_log(format!("replace_and_mark_text_in_range range16={range:?} new={new:?} new_sel={new_sel:?}"));
        self.trace.push(format!("compose {new:?} sel={new_sel:?} over {r:?}"));
        self.text.replace_range(r.clone(), new);
        self.marked = (!new.is_empty()).then(|| r.start..r.start + new.len());
        let start16 = self.off_to_u16(r.start);
        let len16 = new.encode_utf16().count();
        self.sel = new_sel
            .map(|s| self.range_from_u16(&(start16 + s.start.min(len16)..start16 + s.end.min(len16))))
            .unwrap_or(r.start + new.len()..r.start + new.len());
        self.reversed = false;
        self.history_cursor = None;
        self.history_draft.clear();
        self.reset_caret_blink();
        w.notify_text_input_changed(&self.focus);
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        range: Range<usize>,
        _element_bounds: Bounds<Pixels>,
        _w: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let l = self.layout.as_ref()?;
        let r = self.range_from_u16(&range);
        ime_log(format!("bounds_for_range range16={range:?}"));
        let a = l.position_for_index(r.start)?;
        let b = l.position_for_index(r.end).unwrap_or(a);
        Some(Bounds::from_corners(a, point(b.x.max(a.x + px(2.)), b.y + l.line_height())))
    }

    fn character_index_for_point(&mut self, p: Point<Pixels>, _w: &mut Window, _cx: &mut Context<Self>) -> Option<usize> {
        let b = self.bounds?;
        b.contains(&p).then(|| self.off_to_u16(self.index_at(p)))
    }
}

/// AccessKit indexes characters and word starts within a run with `u8`.
const RUN_CHARS: usize = u8::MAX as usize;

/// A piece of the composer text exposed as an AccessKit `TextRun`.
///
/// Each logical line is one or more runs; runs that split a long line are linked with
/// `previous_on_line` / `next_on_line` so line navigation still treats them as one line.
#[derive(Debug, PartialEq)]
struct A11yRun {
    bytes: Range<usize>,
    lengths: Vec<u8>,
    word_starts: Vec<u8>,
    continues_line: bool,
}

/// Characters are graphemes, as AccessKit expects. A grapheme too long for a `u8` length
/// is split into its code points.
fn a11y_characters(text: &str) -> impl Iterator<Item = Range<usize>> + '_ {
    text.grapheme_indices(true).flat_map(|(start, g)| {
        let pieces: Vec<Range<usize>> = if g.len() <= u8::MAX as usize {
            vec![start..start + g.len()]
        } else {
            g.char_indices().map(|(i, c)| start + i..start + i + c.len_utf8()).collect()
        };
        pieces
    })
}

fn a11y_runs(text: &str) -> Vec<A11yRun> {
    let words: Vec<usize> = text
        .split_word_bound_indices()
        .filter(|(_, w)| !w.trim().is_empty())
        .map(|(i, _)| i)
        .collect();
    let mut runs = vec![];
    let mut current = A11yRun { bytes: 0..0, lengths: vec![], word_starts: vec![], continues_line: false };
    let mut line_ended = false;
    for ch in a11y_characters(text) {
        if line_ended || current.lengths.len() == RUN_CHARS {
            let continues_line = !line_ended;
            let start = ch.start;
            runs.push(std::mem::replace(
                &mut current,
                A11yRun { bytes: start..start, lengths: vec![], word_starts: vec![], continues_line },
            ));
        }
        if words.binary_search(&ch.start).is_ok() {
            current.word_starts.push(current.lengths.len() as u8);
        }
        current.lengths.push((ch.end - ch.start) as u8);
        current.bytes.end = ch.end;
        line_ended = text[ch.clone()].ends_with('\n');
    }
    runs.push(current);
    runs
}

/// The run and character index of a byte offset in the composer text.
fn a11y_position(runs: &[A11yRun], offset: usize) -> (usize, usize) {
    let index = runs.iter().position(|r| offset < r.bytes.end).unwrap_or(runs.len() - 1);
    let run = &runs[index];
    let target = offset.clamp(run.bytes.start, run.bytes.end);
    let mut at = run.bytes.start;
    let mut character = 0;
    for len in &run.lengths {
        if at >= target {
            break;
        }
        at += *len as usize;
        character += 1;
    }
    (index, character)
}

/// Adds the composer's text runs and caret/selection, which Windows exposes as UIA TextPattern.
fn write_a11y_text(text: &str, anchor: usize, focus: usize, b: &mut A11ySubtreeBuilder) {
    let runs = a11y_runs(text);
    let ids: Vec<accesskit::NodeId> = (0..runs.len()).map(|i| b.synthetic_node_id(i)).collect();
    for (i, run) in runs.iter().enumerate() {
        let mut node = accesskit::Node::new(Role::TextRun);
        node.set_value(&text[run.bytes.clone()]);
        node.set_character_lengths(run.lengths.clone());
        node.set_word_starts(run.word_starts.clone());
        if run.continues_line {
            node.set_previous_on_line(ids[i - 1]);
        }
        if runs.get(i + 1).is_some_and(|next| next.continues_line) {
            node.set_next_on_line(ids[i + 1]);
        }
        b.push_child(ids[i], node);
    }
    let position = |offset| {
        let (run, character_index) = a11y_position(&runs, offset);
        accesskit::TextPosition { node: ids[run], character_index }
    };
    b.parent_node().set_text_selection(accesskit::TextSelection { anchor: position(anchor), focus: position(focus) });
}

struct ComposerText {
    input: Entity<Composer>,
    inner: StyledText,
    caret_blink_on: bool,
}

impl IntoElement for ComposerText {
    type Element = Self;
    fn into_element(self) -> Self {
        self
    }
}

impl Element for ComposerText {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }
    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }
    fn request_layout(&mut self, id: Option<&GlobalElementId>, ii: Option<&InspectorElementId>, w: &mut Window, cx: &mut App) -> (LayoutId, ()) {
        self.inner.request_layout(id, ii, w, cx)
    }
    fn prepaint(&mut self, id: Option<&GlobalElementId>, ii: Option<&InspectorElementId>, b: Bounds<Pixels>, st: &mut (), w: &mut Window, cx: &mut App) {
        self.inner.prepaint(id, ii, b, st, w, cx);
        // Keep the caret in view. GPUI takes autoscroll requests only while prepainting.
        let (focused, cursor, collapsed) = {
            let c = self.input.read(cx);
            (c.focus.is_focused(w), c.cursor(), c.sel.is_empty())
        };
        if focused && collapsed {
            let layout = self.inner.layout();
            let origin = layout.position_for_index(cursor).unwrap_or(b.origin);
            w.request_autoscroll(Bounds::new(origin, size(px(1.5), layout.line_height())));
        }
    }
    fn paint(&mut self, id: Option<&GlobalElementId>, ii: Option<&InspectorElementId>, bounds: Bounds<Pixels>, rl: &mut (), pp: &mut (), w: &mut Window, cx: &mut App) {
        let focus = self.input.read(cx).focus.clone();
        w.handle_input(&focus, ElementInputHandler::new(bounds, self.input.clone()), cx);
        self.inner.paint(id, ii, bounds, rl, pp, w, cx);
        let layout = self.inner.layout().clone();
        let (cursor, collapsed) = {
            let c = self.input.read(cx);
            (c.cursor(), c.sel.is_empty())
        };
        if focus.is_focused(w) && w.is_window_active() && collapsed && self.caret_blink_on {
            let origin = layout.position_for_index(cursor).unwrap_or(bounds.origin);
            let lh = layout.line_height();
            w.paint_quad(fill(Bounds::new(origin, size(px(1.5), lh)), rgb(fg())));
        }
        let input = self.input.clone();
        input.update(cx, |c, _| {
            c.layout = Some(layout);
            c.bounds = Some(bounds);
        });
        // Drag-select keeps working when the pointer leaves the box.
        let input = self.input.clone();
        w.on_mouse_event(move |e: &MouseMoveEvent, phase, _w, cx| {
            if phase == DispatchPhase::Bubble && e.dragging() {
                input.update(cx, |c, cx| {
                    if c.dragging {
                        let i = c.index_at(e.position);
                        c.select_to(i, _w, cx);
                    }
                });
            }
        });
        let input = self.input.clone();
        w.on_mouse_event(move |_: &MouseUpEvent, _phase, _w, cx| {
            input.update(cx, |c, _| c.dragging = false);
        });
    }
}

impl Render for Composer {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let empty = self.text.is_empty();
        let mut runs: Vec<(Range<usize>, HighlightStyle)> = vec![];
        let len = self.text.len();
        let mut cuts = vec![0, len];
        if !self.sel.is_empty() {
            cuts.extend([self.sel.start, self.sel.end]);
        }
        if let Some(m) = &self.marked {
            cuts.extend([m.start, m.end]);
        }
        cuts.sort_unstable();
        cuts.dedup();
        for w in cuts.windows(2) {
            let (a, b) = (w[0], w[1]);
            if a >= b {
                continue;
            }
            let mut hs = HighlightStyle::default();
            let mut touched = false;
            if !self.sel.is_empty() && self.sel.start <= a && self.sel.end >= b {
                hs.background_color = Some(rgb(sel_bg()).into());
                touched = true;
            }
            if self.marked.as_ref().is_some_and(|m| m.start <= a && m.end >= b) {
                hs.underline = Some(UnderlineStyle { thickness: px(1.), color: Some(rgb(fg()).into()), wavy: false });
                touched = true;
            }
            if touched {
                runs.push((a..b, hs));
            }
        }
        let styled = StyledText::new(if empty { SharedString::from(" ") } else { SharedString::from(self.text.clone()) })
            .with_highlights(runs);
        let focused = self.focus.is_focused(window);
        let caret_active = focused && window.is_window_active() && self.sel.is_empty() && !cx.reduce_motion();
        self.sync_caret_blink(caret_active, window, cx);
        let caret_blink_on = self.caret_blink_on;
        let chat = self.is_chat();
        let lh = px(21.);
        let this = cx.entity();
        let thumbs = self.images.clone();

        div()
            .id("composer")
            .role(Role::MultilineTextInput)
            .aria_label(if self.placeholder == MESSAGE_HINT { "Message" } else { self.placeholder })
            .aria_value(SharedString::from(self.text.clone()))
            .a11y_synthetic_children({
                let text = self.text.clone();
                let focus = self.cursor();
                let anchor = if self.reversed { self.sel.end } else { self.sel.start };
                move |b| write_a11y_text(&text, anchor, focus, b)
            })
            .on_a11y_action(AccessibleAction::SetValue, {
                let editor = this.clone();
                move |data, window, cx| {
                    if let Some(accesskit::ActionData::Value(value)) = data {
                        editor.update(cx, |field, cx| {
                            let range = 0..field.text.encode_utf16().count();
                            field.replace_text_in_range(Some(range), value, window, cx);
                        });
                    }
                }
            })
            .key_context("Composer")
            .track_focus(&self.focus)
            .on_action(cx.listener(Self::do_send))
            .on_action(cx.listener(Self::do_steer))
            .on_action(cx.listener(Self::tab_complete))
            .on_action(cx.listener(Self::newline))
            .on_action(cx.listener(Self::backspace))
            .on_action(cx.listener(Self::delete))
            .on_action(cx.listener(Self::delete_word_back))
            .on_action(cx.listener(Self::delete_word_forward))
            .on_action(cx.listener(Self::left))
            .on_action(cx.listener(Self::right))
            .on_action(cx.listener(Self::word_left))
            .on_action(cx.listener(Self::word_right))
            .on_action(cx.listener(Self::up))
            .on_action(cx.listener(Self::down))
            .on_action(cx.listener(Self::select_left))
            .on_action(cx.listener(Self::select_right))
            .on_action(cx.listener(Self::select_word_left))
            .on_action(cx.listener(Self::select_word_right))
            .on_action(cx.listener(Self::select_up))
            .on_action(cx.listener(Self::select_down))
            .on_action(cx.listener(Self::select_all))
            .on_action(cx.listener(Self::home))
            .on_action(cx.listener(Self::end))
            .on_action(cx.listener(Self::copy))
            .on_action(cx.listener(Self::cut))
            .on_action(cx.listener(Self::paste))
            .on_action(cx.listener(Self::undo_edit))
            .on_action(cx.listener(Self::redo_edit))
            .on_action(cx.listener(Self::palette))
            .on_action(cx.listener(Self::stop))
            .flex()
            .flex_col()
            .gap_2()
            .when(chat, |d| d.px_4().pt(px(14.)).pb_2())
            .when(!chat, |d| {
                d.px(px(10.))
                    .py(px(5.))
                    .rounded(px(8.))
                    .bg(rgb(crate::theme::input_bg()))
                    .border_1()
                    .border_color(if focused { rgb(crate::theme::primary()) } else { rgb(crate::theme::border()) })
            })
            .when(!thumbs.is_empty(), |d| {
                d.child(div().flex().flex_wrap().flex_row().gap_2().children(thumbs.into_iter().enumerate().map(|(idx, im)| {
                    div()
                        .relative()
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap_1()
                        .text_size(px(11.))
                        .text_color(rgb(muted()))
                        .child(img(im.clone()).size(px(56.)).rounded_md().object_fit(ObjectFit::Cover))
                        .child(
                            div()
                                .id(("remove-pasted-image", idx))
                                .role(Role::Button)
                                .aria_label("Remove pasted image")
                                .cursor_pointer()
                                .absolute()
                                .top(px(-4.))
                                .right(px(-4.))
                                .size(px(18.))
                                .rounded_full()
                                .border_1()
                                .border_color(rgb(crate::theme::border()))
                                .bg(rgb(crate::theme::popover()))
                                .hover(|s| s.bg(rgb(crate::theme::destructive())).text_color(rgb(crate::theme::ON_PRIMARY)))
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(crate::theme::icon(crate::theme::Icon::X, 10.))
                                .on_click(cx.listener(move |c, _, _, cx| {
                                    if idx < c.images.len() {
                                        c.images.remove(idx);
                                        cx.notify();
                                    }
                                })),
                        )
                        .child(format!("{:?} {}KB", im.format, im.bytes().len() / 1024))
                })))
            })
            .child(
                div()
                    .id("composer-scroll")
                    .relative()
                    .min_h(lh)
                    .max_h(if chat { px(180.) } else { lh * 8. })
                    .overflow_y_scroll()
                    .font_family(sans())
                    .text_size(px(14.))
                    .line_height(lh)
                    .text_color(rgb(fg()))
                    .on_mouse_down(MouseButton::Left, {
                        let this = this.clone();
                        move |e: &MouseDownEvent, w, cx| {
                            this.update(cx, |c, cx| {
                                w.focus(&c.focus, cx);
                                let i = c.index_at(e.position);
                                if e.click_count >= 3 {
                                    c.dragging = false;
                                    let s = c.line_start(i);
                                    let end = c.line_end(i);
                                    c.sel = s..end;
                                    c.reversed = false;
                                    c.reset_caret_blink();
                                    w.notify_text_selection_changed(&c.focus);
                                    cx.notify();
                                } else if e.click_count == 2 {
                                    c.dragging = false;
                                    c.sel = c.word_range_at(i);
                                    c.reversed = false;
                                    c.reset_caret_blink();
                                    w.notify_text_selection_changed(&c.focus);
                                    cx.notify();
                                } else {
                                    c.dragging = true;
                                    if e.modifiers.shift { c.select_to(i, w, cx) } else { c.move_to(i, w, cx) }
                                }
                            });
                        }
                    })
                    .child(ComposerText { input: this, inner: styled, caret_blink_on })
                    .when(empty, |d| {
                        d.child(
                            div()
                                .absolute()
                                .top_0()
                                .left_0()
                                .text_color(rgb(muted()))
                                .child(self.placeholder),
                        )
                    }),
            )
    }
}

impl Focusable for Composer {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus.clone()
    }
}

#[allow(dead_code)]
const _: &str = MONO;

#[cfg(test)]
mod tests {
    use super::{A11yRun, RUN_CHARS, a11y_position, a11y_runs};

    #[test]
    fn empty_text_still_has_one_run_for_text_pattern() {
        let runs = a11y_runs("");
        assert_eq!(runs, vec![A11yRun { bytes: 0..0, lengths: vec![], word_starts: vec![], continues_line: false }]);
        assert_eq!(a11y_position(&runs, 0), (0, 0));
    }

    #[test]
    fn lines_become_runs_with_graphemes_and_word_starts() {
        let text = "hi e\u{301}x\nnext";
        let runs = a11y_runs(text);
        assert_eq!(runs.len(), 2);
        assert_eq!(&text[runs[0].bytes.clone()], "hi e\u{301}x\n");
        assert_eq!(runs[0].lengths, vec![1, 1, 1, 3, 1, 1]);
        assert_eq!(runs[0].word_starts, vec![0, 3]);
        assert!(!runs[1].continues_line);
        assert_eq!(a11y_position(&runs, 7), (0, 5));
        assert_eq!(a11y_position(&runs, 8), (1, 0));
        assert_eq!(a11y_position(&runs, 9), (1, 1));
        assert_eq!(a11y_position(&runs, text.len()), (1, 4));
    }

    #[test]
    fn long_lines_split_into_linked_runs() {
        let text = "a".repeat(RUN_CHARS + 3);
        let runs = a11y_runs(&text);
        assert_eq!(runs.iter().map(|r| r.lengths.len()).collect::<Vec<_>>(), vec![RUN_CHARS, 3]);
        assert!(runs[1].continues_line);
        assert_eq!(a11y_position(&runs, RUN_CHARS + 1), (1, 1));
    }

    #[::core::prelude::v1::test]
    fn caret_blinks_while_focused_and_stops_on_blur() {
        use super::{CARET_BLINK_INTERVAL, Composer};
        use gpui::{AppContext, EntityInputHandler, TestAppContext, px, size};

        let mut app = TestAppContext::single();
        let window = app.open_window(size(px(400.), px(200.)), |_, cx| Composer::new(cx));
        let composer = window.root(&mut app).unwrap();

        // Activate window, focus composer, and render once so the blink timer starts.
        app.update_window(window.into(), |_, w, cx| {
            w.activate_window();
            let focus = composer.read(cx).focus.clone();
            w.focus(&focus, cx);
        })
        .unwrap();
        app.run_until_parked();

        assert!(composer.read_with(&app, |c, _| c.caret_blink_on && c.caret_blink_task.is_some()));

        // After one interval, caret blinks off.
        app.executor().advance_clock(CARET_BLINK_INTERVAL);
        app.run_until_parked();
        assert!(!composer.read_with(&app, |c, _| c.caret_blink_on));

        // Typing immediately resets the caret solid so it stays visible while editing.
        app.update_window(window.into(), |_, w, cx| {
            composer.update(cx, |c, cx| c.replace_text_in_range(None, "a", w, cx));
        })
        .unwrap();
        app.run_until_parked();
        assert!(composer.read_with(&app, |c, _| c.caret_blink_on && c.caret_blink_task.is_some()));

        // Blurring stops the timer task so unfocused inputs consume zero idle CPU.
        app.update_window(window.into(), |_, w, cx| {
            w.blur(cx);
        })
        .unwrap();
        app.executor().advance_clock(CARET_BLINK_INTERVAL);
        app.run_until_parked();
        assert!(composer.read_with(&app, |c, _| c.caret_blink_on && c.caret_blink_task.is_none()));
    }

    #[::core::prelude::v1::test]
    fn prompt_history_recalls_and_restores_draft() {
        use super::Composer;
        use gpui::{AppContext, TestAppContext, px, size};

        let mut app = TestAppContext::single();
        let window = app.open_window(size(px(400.), px(200.)), |_, cx| Composer::new(cx));
        let composer = window.root(&mut app).unwrap();

        app.update_window(window.into(), |_, _, cx| {
            composer.update(cx, |c, _| {
                c.push_history("first prompt");
                c.push_history("first prompt"); // consecutive duplicate ignored
                c.push_history("second prompt");
                assert_eq!(c.history, vec!["first prompt", "second prompt"]);

                // Non-empty draft should not be overwritten by Up until empty.
                c.text = "in progress".into();
                c.sel = 11..11;
                assert!(!c.recall_history_up());
                assert_eq!(c.text, "in progress");

                // Empty composer steps backward through history and forward back to empty.
                c.text.clear();
                c.sel = 0..0;
                assert!(c.recall_history_up());
                assert_eq!(c.text, "second prompt");
                assert!(c.recall_history_up());
                assert_eq!(c.text, "first prompt");
                // Clamps at oldest entry.
                assert!(c.recall_history_up());
                assert_eq!(c.text, "first prompt");

                // Stepping down moves forward and restores the empty draft.
                assert!(c.recall_history_down());
                assert_eq!(c.text, "second prompt");
                assert!(c.recall_history_down());
                assert_eq!(c.text, "");
                assert!(!c.recall_history_down());
            });
        })
        .unwrap();
    }

    #[::core::prelude::v1::test]
    fn word_navigation_selection_and_undo_redo_work() {
        use super::Composer;
        use gpui::{AppContext, EntityInputHandler, TestAppContext, px, size};

        let mut app = TestAppContext::single();
        let window = app.open_window(size(px(400.), px(200.)), |_, cx| Composer::new(cx));
        let composer = window.root(&mut app).unwrap();

        app.update_window(window.into(), |_, w, cx| {
            composer.update(cx, |c, cx| {
                c.replace_text_in_range(None, "hello_world foo-bar", w, cx);
                assert_eq!(c.text, "hello_world foo-bar");
                assert_eq!(c.prev_word(c.text.len()), 16); // before "bar"
                assert_eq!(c.prev_word(16), 15); // before "-"
                assert_eq!(c.prev_word(15), 12); // before "foo"
                assert_eq!(c.prev_word(12), 0); // before "hello_world"
                assert_eq!(c.next_word(0), 11); // after "hello_world"
                assert_eq!(c.next_word(11), 15); // after "foo"
                assert_eq!(c.word_range_at(3), 0..11); // "hello_world"

                c.replace_text_in_range(None, " baz", w, cx);
                assert_eq!(c.text, "hello_world foo-bar baz");
                assert!(c.undo());
                assert_eq!(c.text, "hello_world foo-bar");
                assert!(c.redo());
                assert_eq!(c.text, "hello_world foo-bar baz");
            });
        })
        .unwrap();
    }
}
