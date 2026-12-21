use super::*;
use crate::interaction::{Request, Response};
use std::{collections::HashMap, sync::Arc};
use zest_core::{StoredMessage, ThreadInputTarget, thread::AssistantStep};

pub struct ChatChanged;

/// A card's heading: its icon, then text that wraps inside the card. A question
/// from a model can run to two or three sentences, and on one line it ran past
/// the card's edge.
fn card_heading(icon: crate::theme::Icon, color: u32, text: impl Into<SharedString>) -> Div {
    div()
        .flex()
        .items_start()
        .gap_2()
        .font_weight(FontWeight::SEMIBOLD)
        .child(div().flex_none().pt(px(2.)).child(crate::theme::icon(icon, 14.).text_color(rgb(color))))
        .child(div().flex_1().min_w_0().child(text.into()))
}

#[cfg(test)]
mod tests {
    use super::{
        HashMap, StoredMessage, active_at_mention, append_saved_rows, collect_workspace_paths,
        filter_mention_paths, parse_local_file_ref, session_parts, Trace, TraceKind,
    };

    type Seen = std::rc::Rc<std::cell::RefCell<HashMap<&'static str, gpui::Bounds<gpui::Pixels>>>>;

    struct NarrowCard(Seen);

    const LONG: &str = "La página del router (http://192.168.0.1) ya está abierta en la ventana del navegador y está en la pantalla de inicio de sesión. ¿Ya entraste?";

    /// A layer over its parent that records where the parent was laid out.
    fn measure(seen: &Seen, name: &'static str) -> impl gpui::IntoElement {
        use gpui::Styled;
        let seen = seen.clone();
        gpui::canvas(move |bounds, _, _| { seen.borrow_mut().insert(name, bounds); }, |_, _, _, _| {})
            .absolute()
            .top_0()
            .left_0()
            .size_full()
    }

    impl gpui::Render for NarrowCard {
        fn render(&mut self, _: &mut gpui::Window, _: &mut gpui::Context<Self>) -> impl gpui::IntoElement {
            use crate::ui::{self, Variant};
            use gpui::{ParentElement, Styled, div, px};
            div()
                .w(px(320.))
                .flex()
                .flex_col()
                .child(
                    super::card_heading(crate::theme::Icon::CircleQuestionMark, 0, LONG)
                        .relative()
                        .child(measure(&self.0, "heading")),
                )
                .child(
                    div().flex().flex_wrap().child(
                        ui::wrapping(ui::button("choice", Variant::Outline, None, LONG, |_, _, _| {}))
                            .relative()
                            .child(measure(&self.0, "choice")),
                    ),
                )
        }
    }

    #[::core::prelude::v1::test]
    fn a_long_question_and_its_choices_wrap_inside_the_card() {
        let seen = Seen::default();
        let mut app = gpui::TestAppContext::single();
        let card = seen.clone();
        let (_, cx) = app.add_window_view(move |_, _| NarrowCard(card));
        cx.run_until_parked();
        for name in ["heading", "choice"] {
            let bounds = *seen.borrow().get(name).expect(name);
            assert!(bounds.right() <= gpui::px(320.), "{name} runs past the card: {bounds:?}");
            assert!(bounds.size.height >= gpui::px(40.), "{name} stays on one line: {bounds:?}");
        }
    }

    #[test]
    fn parse_local_file_ref_resolves_relative_and_file_urls_with_lines() {
        let dir = std::env::temp_dir().join(format!("zest-fileref-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        let file = dir.join("src/main.rs");
        std::fs::write(&file, "fn main() {}\n").unwrap();

        assert_eq!(
            parse_local_file_ref("src/main.rs:42", &dir),
            Some(("src/main.rs".into(), Some(42)))
        );
        assert_eq!(
            parse_local_file_ref("./src/main.rs:12:5", &dir),
            Some(("src/main.rs".into(), Some(12)))
        );
        assert_eq!(
            parse_local_file_ref("src/main.rs#L10-L20", &dir),
            Some(("src/main.rs".into(), Some(10)))
        );
        let file_url = format!(
            "file:///{}#L7",
            file.to_string_lossy().replace('\\', "/").trim_start_matches('/')
        );
        assert_eq!(
            parse_local_file_ref(&file_url, &dir),
            Some(("src/main.rs".into(), Some(7)))
        );
        assert_eq!(parse_local_file_ref("https://example.com/src/main.rs", &dir), None);
        assert_eq!(parse_local_file_ref("../outside.rs", &dir), None);
        assert_eq!(parse_local_file_ref("src/missing.rs:3", &dir), None);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn active_at_mention_extracts_tokens_and_ignores_emails() {
        assert_eq!(active_at_mention("@", 1), Some((0, "")));
        assert_eq!(active_at_mention("@src/main", 9), Some((0, "src/main")));
        assert_eq!(active_at_mention("check @crates/core/lib", 22), Some((6, "crates/core/lib")));
        assert_eq!(active_at_mention("email user@example.com", 22), None);
        assert_eq!(active_at_mention("done @src/main.rs now", 21), None);
        assert_eq!(active_at_mention("check @src/main.rs now", 18), Some((6, "src/main.rs")));
    }

    #[test]
    fn filter_mention_paths_ranks_filename_and_fuzzy_matches() {
        let paths = vec![
            ("README.md".into(), false),
            ("crates".into(), true),
            ("crates/desktop/src/main.rs".into(), false),
            ("crates/desktop/src/composer.rs".into(), false),
            ("crates/core/src/lib.rs".into(), false),
        ];
        // Empty query returns shallowest paths first.
        let top = filter_mention_paths(&paths, "");
        assert_eq!(top[0].0, "README.md");

        // Filename prefix outranks path substring.
        let main = filter_mention_paths(&paths, "main");
        assert_eq!(main[0].0, "crates/desktop/src/main.rs");

        // Fuzzy subsequence match finds nested files.
        let fuzzy = filter_mention_paths(&paths, "cdsm");
        assert_eq!(fuzzy[0].0, "crates/desktop/src/main.rs");
    }

    #[test]
    fn collect_workspace_paths_skips_ignored_dirs() {
        let dir = std::env::temp_dir().join(format!("zest-mention-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::create_dir_all(dir.join("node_modules/pkg")).unwrap();
        std::fs::create_dir_all(dir.join(".git/objects")).unwrap();
        std::fs::write(dir.join("src/lib.rs"), "").unwrap();
        std::fs::write(dir.join("node_modules/pkg/index.js"), "").unwrap();
        std::fs::write(dir.join(".git/HEAD"), "").unwrap();

        let paths = collect_workspace_paths(&dir);
        let _ = std::fs::remove_dir_all(&dir);

        assert!(paths.iter().any(|(p, d)| p == "src" && *d));
        assert!(paths.iter().any(|(p, d)| p == "src/lib.rs" && !*d));
        assert!(!paths.iter().any(|(p, _)| p.contains("node_modules") || p.contains(".git")));
    }

    #[test]
    fn session_line_splits_into_model_and_context() {
        assert_eq!(session_parts("demo  ·  offline  ·  high"), ("offline".into(), None));
        assert_eq!(
            session_parts("demo  ·  offline  ·  1% context  ·  127330 tokens left (estimated)"),
            ("offline".into(), Some(("1%".into(), "127K".into())))
        );
        assert_eq!(session_parts("openai"), ("openai".into(), None));
        assert_eq!(session_parts(""), ("Model".into(), None));
    }
    use serde_json::json;

    /// A finished turn reads as its answer: each run of two or more finished
    /// steps sits behind one "Worked for ..." row, a lone step stays visible,
    /// a failed step folds too and is counted, and a step still waiting on the
    /// user stays in view and splits the run.
    #[test]
    fn finished_steps_fold_behind_one_row_and_count_failures() {
        let messages: Vec<StoredMessage> = serde_json::from_value(json!([
            {"role":"user","id":"q","text":"go"},
            {"role":"assistant","id":"a","text":"done",
             "steps":[{"kind":"activity","id":"1"},{"kind":"activity","id":"2"},
                      {"kind":"activity","id":"x"},{"kind":"activity","id":"3"}],
             "providerActivity":[
                {"id":"1","title":"$ cargo build","status":"done","startedAt":1000,"finishedAt":3000},
                {"id":"2","title":"$ cargo test","status":"done","startedAt":3000,"finishedAt":43400},
                {"id":"x","title":"$ npm test","status":"failed"},
                {"id":"3","title":"Editing a.rs","status":"done"}]},
            {"role":"assistant","id":"b","text":"waiting",
             "steps":[{"kind":"activity","id":"4"},{"kind":"activity","id":"w"},{"kind":"activity","id":"5"}],
             "providerActivity":[
                {"id":"4","title":"$ ls","status":"done"},
                {"id":"w","title":"$ rm x","status":"awaiting_approval"},
                {"id":"5","title":"$ pwd","status":"done"}]}
        ]))
        .unwrap();
        let mut rows = Vec::new();
        let mut index = HashMap::new();
        append_saved_rows(&messages, &mut rows, &mut index);
        let shape: Vec<String> = rows
            .iter()
            .map(|m| {
                let what = match &m.trace {
                    Some(Trace { kind: TraceKind::Fold { steps, secs, failed }, .. }) => {
                        crate::view::fold_label(*steps, *secs, *failed)
                    }
                    Some(Trace { title, .. }) => title.clone(),
                    None if m.user => "user".into(),
                    None => "answer".into(),
                };
                if m.hidden { format!("({what})") } else { what }
            })
            .collect();
        assert_eq!(
            shape,
            [
                "user",
                "Worked for 42s \u{b7} 4 steps \u{b7} 1 failed",
                "($ cargo build)",
                "($ cargo test)",
                "($ npm test)",
                "(Editing a.rs)",
                "answer",
                "$ ls",
                "$ rm x",
                "$ pwd",
                "answer",
            ]
        );
        assert_eq!(index["a"], 6);
    }

    #[test]
    fn search_indexes_the_visible_answer_after_traces_across_appends() {
        let prefix = serde_json::from_value(json!([
            {"role":"user","id":"q","text":"question"},
            {"role":"assistant","id":"legacy","thinking":"reasoning","text":"legacy answer"}
        ]))
        .unwrap();
        let suffix = serde_json::from_value(json!([
            {"role":"assistant","id":"new","text":"new answer","error":"later error",
             "steps":[{"kind":"activity","id":"b"},{"kind":"tool","id":"missing"},
                      {"kind":"thinking","text":"more reasoning"},{"kind":"activity","id":"a"}],
             "providerActivity":[{"id":"a","title":"first","status":"done"},
                                 {"id":"b","title":"second","status":"done"}]},
            {"role":"assistant","id":"empty"}
        ]))
        .unwrap();
        let mut rows = Vec::new();
        let mut index = HashMap::new();
        for batch in [prefix, suffix] {
            let messages: Vec<StoredMessage> = batch;
            append_saved_rows(&messages, &mut rows, &mut index);
        }
        // "new" has three finished steps, folded behind one row before its answer.
        assert_eq!((index["q"], index["legacy"], index["new"]), (0, 2, 7));
        assert!(rows[index["new"]].trace.is_none());
        assert_eq!(rows[index["new"]].doc.units[0].text.as_ref(), "new answer");
        assert!(!index.contains_key("empty"));
    }
}
impl EventEmitter<ChatChanged> for Root {}
/// The agent started using the browser: show it beside the chat.
pub struct ShowBrowser;
impl EventEmitter<ShowBrowser> for Root {}
pub struct ChooseModel(pub Option<Point<Pixels>>);
impl EventEmitter<ChooseModel> for Root {}
pub struct ChooseMode(pub Point<Pixels>);
impl EventEmitter<ChooseMode> for Root {}
pub struct ShowContext(pub Point<Pixels>);
impl EventEmitter<ShowContext> for Root {}
pub struct ComposerOpenFolder;
impl EventEmitter<ComposerOpenFolder> for Root {}
pub struct ComposerOpenChanges;
impl EventEmitter<ComposerOpenChanges> for Root {}
pub struct ComposerOpenPr;
impl EventEmitter<ComposerOpenPr> for Root {}
pub struct ForkFromChat;
impl EventEmitter<ForkFromChat> for Root {}
/// A web link clicked in the chat, for the Zest Browser.
pub struct OpenLink(pub String);
impl EventEmitter<OpenLink> for Root {}
pub struct OpenLocalFile {
    pub rel_path: String,
    pub line: Option<usize>,
}
impl EventEmitter<OpenLocalFile> for Root {}

/// Parses a Markdown link destination or inline-code token like `src/main.rs:42`,
/// `src/main.rs#L10-L20`, or `file:///.../src/main.rs#L7` and resolves it safely inside
/// `project_root`. Returns `(project_relative_forward_slash_path, optional_1_based_line)`.
pub(crate) fn parse_local_file_ref(
    raw: &str,
    project_root: &std::path::Path,
) -> Option<(String, Option<usize>)> {
    let trimmed = raw
        .trim()
        .trim_matches(|c| matches!(c, '`' | '\'' | '"' | '(' | ')' | '<' | '>'));
    if trimmed.is_empty()
        || trimmed.starts_with("http://")
        || trimmed.starts_with("https://")
        || trimmed.starts_with("mailto:")
    {
        return None;
    }

    let mut path_part = trimmed;
    let mut line: Option<usize> = None;

    // Extract `#L123` or `#L123-L145` fragment if present.
    if let Some((before, frag)) = path_part.split_once('#') {
        path_part = before;
        let frag = frag.strip_prefix('L').or_else(|| frag.strip_prefix('l')).unwrap_or(frag);
        let digits: String = frag.chars().take_while(|c| c.is_ascii_digit()).collect();
        if let Ok(n) = digits.parse::<usize>()
            && n > 0
        {
            line = Some(n);
        }
    }

    // Handle `file://` URLs.
    if let Some(rest) = path_part.strip_prefix("file://") {
        let mut decoded = rest.replace("%20", " ");
        // Strip leading slash before Windows drive letters like `/D:/...`.
        if decoded.len() >= 3
            && decoded.starts_with('/')
            && decoded.as_bytes()[1].is_ascii_alphabetic()
            && decoded.as_bytes()[2] == b':'
        {
            decoded.remove(0);
        }
        return resolve_file_candidate(&decoded, line, project_root, true);
    }

    // Extract trailing `:line` or `:line:col` when not clobbering a Windows drive prefix (`C:\...`).
    if line.is_none() {
        let mut candidate = path_part;
        // Strip optional `:col` then `:line`, keeping drive letter colon intact (index > 1).
        if let Some((head, tail)) = candidate.rsplit_once(':')
            && head.len() > 1
            && !tail.is_empty()
            && tail.bytes().all(|b| b.is_ascii_digit())
            && let Ok(last_num) = tail.parse::<usize>()
        {
            if let Some((head2, mid)) = head.rsplit_once(':')
                && head2.len() > 1
                && !mid.is_empty()
                && mid.bytes().all(|b| b.is_ascii_digit())
                && let Ok(line_num) = mid.parse::<usize>()
            {
                candidate = head2;
                if line_num > 0 {
                    line = Some(line_num);
                }
            } else {
                candidate = head;
                if last_num > 0 {
                    line = Some(last_num);
                }
            }
        }
        path_part = candidate;
    }

    resolve_file_candidate(path_part, line, project_root, false)
}

fn resolve_file_candidate(
    path_part: &str,
    line: Option<usize>,
    project_root: &std::path::Path,
    allow_absolute: bool,
) -> Option<(String, Option<usize>)> {
    let cleaned = path_part.trim();
    if cleaned.is_empty() || cleaned.contains('\0') {
        return None;
    }
    let root_canon = std::fs::canonicalize(project_root).ok()?;
    let candidate = std::path::PathBuf::from(cleaned);
    let target = if candidate.is_absolute() {
        if !allow_absolute && !cleaned.contains('/') && !cleaned.contains('\\') {
            return None;
        }
        candidate
    } else {
        let rel = cleaned.strip_prefix("./").or_else(|| cleaned.strip_prefix(".\\")).unwrap_or(cleaned);
        if rel.split(['/', '\\']).any(|seg| seg == "..") {
            return None;
        }
        project_root.join(rel)
    };
    let target_canon = std::fs::canonicalize(&target).ok()?;
    if !target_canon.is_file() {
        return None;
    }
    let rel = target_canon.strip_prefix(&root_canon).ok()?;
    let rel_str = rel
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/");
    (!rel_str.is_empty()).then_some((rel_str, line))
}

pub fn button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    use crate::theme;
    let label = label.into();
    // Panels mark the current choice with a leading check (see `workspace::mark`); draw it
    // as a selected chip.
    let selected = label.strip_prefix("✓ ").map(|s| SharedString::from(s.to_string()));
    div()
        .id(id)
        .role(Role::Button)
        .aria_label(label.clone())
        .tab_index(0)
        .cursor_pointer()
        .flex()
        .items_center()
        .gap_1()
        .rounded(px(6.))
        .px_2()
        .py_1()
        .text_size(px(13.))
        .text_color(rgb(theme::secondary_foreground()))
        .hover(|s| s.bg(rgb(theme::secondary())).text_color(rgb(theme::foreground())))
        .focus_visible(|s| s.bg(rgb(theme::accent())).text_color(rgb(theme::foreground())))
        .when(selected.is_some(), |d| {
            d.bg(theme::alpha(theme::primary(), 0.18))
                .text_color(rgb(theme::foreground()))
                .child(theme::icon(theme::Icon::Check, 12.).text_color(rgb(theme::primary_hover())))
        })
        .child(selected.unwrap_or(label))
        .on_click(click)
}

const MENTION_MAX_DEPTH: usize = 8;
const MENTION_MAX_ENTRIES: usize = 4_000;
const MENTION_SKIP_DIRS: &[&str] = &[
    ".git",
    "target",
    "node_modules",
    ".next",
    "dist",
    "build",
    ".zest",
    ".venv",
    "__pycache__",
    ".cache",
];

fn collect_workspace_paths(root: &std::path::Path) -> Vec<(String, bool)> {
    let mut out = Vec::new();
    let mut queue = std::collections::VecDeque::new();
    queue.push_back((root.to_path_buf(), String::new(), 0usize));

    while let Some((dir, prefix, depth)) = queue.pop_front() {
        if depth >= MENTION_MAX_DEPTH || out.len() >= MENTION_MAX_ENTRIES {
            break;
        }
        let Ok(read_dir) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut entries: Vec<_> = read_dir.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            if out.len() >= MENTION_MAX_ENTRIES {
                break;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            let is_dir = ft.is_dir();
            if is_dir && MENTION_SKIP_DIRS.contains(&name.as_str()) {
                continue;
            }
            let rel = if prefix.is_empty() {
                name
            } else {
                format!("{prefix}/{name}")
            };
            out.push((rel.clone(), is_dir));
            if is_dir && depth + 1 < MENTION_MAX_DEPTH {
                queue.push_back((entry.path(), rel, depth + 1));
            }
        }
    }
    out
}

/// Returns `(token_start_byte, query_without_at)` when the caret sits inside an `@mention`
/// token at the start of the text or right after whitespace (ignoring email addresses).
fn active_at_mention(text: &str, cursor: usize) -> Option<(usize, &str)> {
    let mut end = cursor.min(text.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let before = &text[..end];
    let token_start = before
        .rfind(char::is_whitespace)
        .map(|i| i + before[i..].chars().next().map_or(1, char::len_utf8))
        .unwrap_or(0);
    let token = &before[token_start..];
    let query = token.strip_prefix('@')?;
    Some((token_start, query))
}

fn fuzzy_subsequence(query: &str, haystack: &str) -> bool {
    let mut hay = haystack.chars();
    query.chars().all(|q| hay.by_ref().any(|h| h == q))
}

/// Filters and ranks workspace `(relative_path, is_dir)` entries for `@` autocomplete.
fn filter_mention_paths<'a>(paths: &'a [(String, bool)], query: &str) -> Vec<&'a (String, bool)> {
    let norm_query = query.replace('\\', "/").to_ascii_lowercase();
    if norm_query.is_empty() {
        let mut ranked: Vec<(usize, &str, &(String, bool))> = paths
            .iter()
            .map(|entry| (entry.0.matches('/').count(), entry.0.as_str(), entry))
            .collect();
        ranked.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(b.1)));
        return ranked.into_iter().take(8).map(|(_, _, e)| e).collect();
    }
    let mut scored: Vec<(u8, usize, &str, &(String, bool))> = paths
        .iter()
        .filter_map(|entry| {
            let lower = entry.0.to_ascii_lowercase();
            let file_name = lower.rsplit('/').next().unwrap_or(lower.as_str());
            let rank = if file_name.starts_with(&norm_query) {
                0
            } else if lower.starts_with(&norm_query) {
                1
            } else if file_name.contains(&norm_query) {
                2
            } else if lower.contains(&norm_query) {
                3
            } else if fuzzy_subsequence(&norm_query, &lower) {
                4
            } else {
                return None;
            };
            Some((rank, entry.0.len(), entry.0.as_str(), entry))
        })
        .collect();
    scored.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)).then_with(|| a.2.cmp(b.2)));
    scored.into_iter().take(8).map(|(_, _, _, e)| e).collect()
}

/// Splits the session line ("provider · model · effort", or "provider · model · N% context ·
/// T tokens left (source)") into the model and, when known, the context use and tokens left.
fn session_parts(label: &str) -> (String, Option<(String, String)>) {
    let parts: Vec<&str> = label.split('·').map(str::trim).filter(|p| !p.is_empty()).collect();
    let model = parts.get(1).or(parts.first()).map_or("Model".to_string(), |m| m.to_string());
    let percent = parts.iter().find_map(|p| p.strip_suffix(" context"));
    let left = parts.iter().find_map(|p| p.split_once(" tokens left").map(|(n, _)| n));
    let context = percent.zip(left).map(|(percent, left)| {
        let left = match left.parse::<u64>() {
            Ok(n) if n >= 1000 => format!("{}K", n / 1000),
            _ => left.to_string(),
        };
        (percent.to_string(), left)
    });
    (model, context)
}

fn recorded(label: &str, status: &str, title: String, body: Doc) -> Msg {
    Msg::trace(
        Trace {
            kind: TraceKind::Recorded {
                label: label.into(),
                status: status.into(),
            },
            title,
            open: false,
            user_toggled: false,
        },
        body,
    )
}

fn span(started: Option<u64>, finished: Option<u64>) -> Option<(u64, u64)> {
    let started = started.or(finished)?;
    Some((started, finished.unwrap_or(started)))
}

/// A finished step that can go behind a fold. A running or waiting step stays
/// in view and splits the run around it. A failed one folds too, and the fold
/// counts it: a command that exits non-zero is routine for an agent.
fn foldable(m: &Msg) -> bool {
    matches!(
        &m.trace,
        Some(Trace { kind: TraceKind::Recorded { status, .. }, .. })
            if !matches!(status.as_str(), "running" | "awaiting_approval")
    )
}

fn failed(m: &Msg) -> bool {
    matches!(
        &m.trace,
        Some(Trace { kind: TraceKind::Recorded { status, .. }, .. })
            if matches!(status.as_str(), "error" | "failed")
    )
}

/// Puts each run of two or more finished steps in `rows[from..]` behind one
/// "Worked for 42s · 6 steps" row (with "· 1 failed" when one did), after Detent's agent chat: a finished turn
/// reads as its answer, and the steps are a click away. A single step stays a
/// row of its own.
fn fold_steps(rows: &mut Vec<Msg>, from: usize) {
    let mut i = from;
    while i < rows.len() {
        if !foldable(&rows[i]) {
            i += 1;
            continue;
        }
        let start = i;
        while i < rows.len() && foldable(&rows[i]) {
            i += 1;
        }
        let steps = i - start;
        if steps < 2 {
            continue;
        }
        let run = &rows[start..i];
        let first = run.iter().filter_map(|m| m.span.map(|s| s.0)).min();
        let last = run.iter().filter_map(|m| m.span.map(|s| s.1)).max();
        let secs = first.zip(last).filter(|(a, b)| b >= a).map(|(a, b)| (b - a) as f32 / 1000.);
        let failures = run.iter().filter(|m| failed(m)).count();
        for m in &mut rows[start..i] {
            m.hidden = true;
        }
        let fold = Trace {
            kind: TraceKind::Fold { steps, secs, failed: failures },
            title: String::new(),
            open: false,
            user_toggled: false,
        };
        rows.insert(start, Msg::trace(fold, Doc::default()));
        i += 1;
    }
}

fn append_saved_rows(
    messages: &[StoredMessage],
    rows: &mut Vec<Msg>,
    text_rows: &mut HashMap<String, usize>,
) {
    for message in messages {
        match message {
            StoredMessage::User { id, text, .. } => {
                text_rows.insert(id.clone(), rows.len());
                rows.push(Msg::user(text, 0));
            }
            StoredMessage::Assistant {
                id,
                text,
                thinking,
                tools,
                provider_activity,
                steps,
                error,
                ..
            } => {
                let think = |s: &str| recorded("Thought", "", String::new(), Doc::plain(s));
                let tool = |t: &zest_core::ThreadToolPart| {
                    let summary = t.summary.as_deref().unwrap_or_default();
                    let mut row = recorded(
                        &t.name,
                        &t.status,
                        crate::view::summary_title(summary),
                        tool_body(summary, t.diff.as_deref()),
                    );
                    row.artifacts.extend(crate::artifact::metadata_document(t.metadata.as_ref()).map(crate::artifact::Artifact::Html));
                    row.span = span(t.started_at, t.finished_at);
                    row
                };
                let activity = |a: &zest_core::thread::ActivityPart| {
                    let mut row = recorded("Provider", &a.status, a.title.clone(), Doc::default());
                    row.span = span(a.started_at, a.finished_at);
                    row
                };
                let first_step = rows.len();
                if steps.is_empty() {
                    if !thinking.is_empty() {
                        rows.push(think(thinking));
                    }
                    rows.extend(tools.iter().map(tool));
                    rows.extend(provider_activity.iter().map(activity));
                } else {
                    let tools_by_id: HashMap<_, _> =
                        tools.iter().rev().map(|t| (t.id.as_str(), t)).collect();
                    let activity_by_id: HashMap<_, _> = provider_activity
                        .iter()
                        .rev()
                        .map(|a| (a.id.as_str(), a))
                        .collect();
                    for step in steps {
                        match step {
                            AssistantStep::Thinking { text } => rows.push(think(text)),
                            AssistantStep::Tool { id } => {
                                rows.extend(tools_by_id.get(id.as_str()).copied().map(tool))
                            }
                            AssistantStep::Activity { id } => {
                                rows.extend(activity_by_id.get(id.as_str()).copied().map(activity))
                            }
                        }
                    }
                }
                fold_steps(rows, first_step);
                if !text.is_empty() {
                    text_rows.insert(id.clone(), rows.len());
                    let mut row = Msg::assistant(md::parse(text));
                    row.artifacts = crate::artifact::from_reply(text);
                    rows.push(row);
                }
                if let Some(message) = error {
                    rows.push(Msg::assistant(Doc::plain(message)));
                }
            }
        }
    }
}

impl Root {
    pub fn open_chat(chat: native::Chat, window: &Window, cx: &mut Context<Self>) -> Self {
        let args = Args {
            a11y: true,
            ..Default::default()
        };
        let mut view = Self::new(args, chat.bridge(), window.window_handle(), cx);
        view.session_label = chat.session_label();
        let saved_prompts: Vec<String> = chat
            .thread
            .lock()
            .unwrap()
            .messages
            .iter()
            .filter_map(|m| match m {
                StoredMessage::User { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect();
        view.composer.update(cx, |c, _| {
            for prompt in saved_prompts {
                c.push_history(&prompt);
            }
        });
        view.native = Some(chat);
        view.restore_native();
        view.refresh_git_stats(cx);
        view.refresh_mention_paths(cx);
        view
    }

    /// The saved user message shown at transcript row `row`, if any.
    pub fn message_at(&self, row: usize) -> Option<String> {
        self.native_text_rows.iter().find(|(_, r)| **r == row).map(|(id, _)| id.clone())
    }

    /// Takes a sent message back into the composer: the chat returns to just before it.
    pub fn edit_message(&mut self, message_id: &str, cx: &mut Context<Self>) {
        if self.turn_active {
            return;
        }
        let Some(chat) = self.native.clone() else { return };
        match chat.edit_message(message_id) {
            Ok(text) => {
                self.native_start = None;
                self.restore_native();
                self.composer.update(cx, |field, cx| {
                    field.sel = text.len()..text.len();
                    field.text = text;
                    cx.notify();
                });
                cx.emit(ChatChanged);
            }
            Err(e) => self.note = e.to_string(),
        }
        cx.notify();
    }

    /// Re-runs the user turn that produced the assistant reply at `answer_ix`.
    pub fn retry_turn(&mut self, answer_ix: usize, cx: &mut Context<Self>) {
        if self.turn_active {
            return;
        }
        let Some(user_ix) = (0..answer_ix).rev().find(|&i| self.msgs.get(i).is_some_and(|m| m.user)) else {
            return;
        };
        let Some(user_id) = self.message_at(user_ix) else {
            return;
        };
        let Some(chat) = self.native.clone() else {
            return;
        };
        match chat.edit_message(&user_id) {
            Ok(text) => {
                self.native_start = None;
                self.restore_native();
                cx.emit(ChatChanged);
                self.submit_native(&text, &[], cx);
            }
            Err(e) => {
                self.note = e.to_string();
                cx.notify();
            }
        }
    }

    /// Triggers manual context compaction when idle.
    pub fn trigger_compact(&mut self, cx: &mut Context<Self>) {
        if self.turn_active || self.native.is_none() {
            return;
        }
        self.turn_active = true;
        self.stop_requested = false;
        self.note = "Compacting context…".into();
        let _ = self.cmd_tx.send(Cmd::Compact);
        cx.notify();
    }

    pub fn restore_native(&mut self) {
        let chat = self.native.as_ref().unwrap();
        let t = chat.thread.lock().unwrap();
        let (row, message) = self.native_start.take().unwrap_or((0, 0));
        self.live_fold = None;
        let old_len = self.msgs.len();
        self.msgs.truncate(row);
        if row == 0 {
            self.native_text_rows.clear();
        }
        append_saved_rows(
            &t.messages[message..],
            &mut self.msgs,
            &mut self.native_text_rows,
        );
        self.list.splice(row..old_len, self.msgs.len() - row);
        self.pending.clear();
        for input in t.pending_inputs.iter().filter(|p| {
            matches!(
                p.target,
                ThreadInputTarget::Followup | ThreadInputTarget::Steer
            )
        }) {
            self.pending.push_back(QueuedPrompt {
                id: self.next_prompt_id,
                saved_id: Some(input.id.clone()),
                attachments: input.attachments.len(),
                text: input.text.clone(),
                images: input
                    .attachments
                    .iter()
                    .filter(|a| a.kind.as_deref() == Some("image"))
                    .count(),
                steer: input.target == ThreadInputTarget::Steer,
            });
            self.next_prompt_id += 1;
        }
        self.live = None;
        self.think = None;
        self.tools.clear();
    }

    pub fn reveal_message(&self, id: &str) -> bool {
        let index = self.native_text_rows.get(id).copied().or_else(|| {
            // A streamed turn has provisional rows until the terminal save.
            let (user_row, first) = self.native_start?;
            let thread = self.native.as_ref()?.thread.lock().ok()?;
            let message = thread
                .messages
                .get(first..)?
                .iter()
                .find(|msg| msg.id() == id)?;
            match message {
                StoredMessage::User { .. } => Some(user_row),
                StoredMessage::Assistant { .. } => self.live,
            }
        });
        let Some(row) = index.filter(|row| *row < self.msgs.len()) else {
            return false;
        };
        self.list.set_follow_mode(FollowMode::Normal);
        self.list.scroll_to_reveal_item(row);
        true
    }

    pub fn update_activity(&mut self, id: String, title: String, status: String) {
        let key = format!("provider/{id}");
        let row = recorded("Provider", &status, title, Doc::default());
        if let Some((_, ix, _)) = self.tools.iter().find(|(k, _, _)| k == &key) {
            let ix = *ix;
            // A folded step keeps its place behind the fold.
            let hidden = self.msgs[ix].hidden;
            self.msgs[ix] = row;
            self.msgs[ix].hidden = hidden;
            self.list.remeasure_items(ix..ix + 1);
        } else {
            self.finish_think();
            self.begin_step();
            let ix = self.push(row);
            self.tools.push((key, ix, Instant::now()));
        }
        self.refold_live();
    }

    pub(crate) fn accept_submission(&mut self, text: &str, images: &[Arc<Image>]) -> zest_core::Result<()> {
        self.accept_submission_with_target(text, images, false)
    }

    fn accept_submission_with_target(
        &mut self,
        text: &str,
        images: &[Arc<Image>],
        steer: bool,
    ) -> zest_core::Result<()> {
        let mut files = self.files.clone();
        for (i, img) in images.iter().enumerate() {
            let media = match img.format {
                ImageFormat::Png => "image/png",
                ImageFormat::Jpeg => "image/jpeg",
                ImageFormat::Webp => "image/webp",
                ImageFormat::Gif => "image/gif",
                _ => {
                    return Err(zest_core::HarnessError::Other(
                        "Unsupported clipboard image format".into(),
                    ));
                }
            };
            let file = attachments::prepare_image_bytes(
                img.bytes(),
                media,
                &format!("Pasted image {}", i + 1),
            );
            if file.status != "done" {
                return Err(zest_core::HarnessError::Other(file.detail));
            }
            files.push(native::prepared(file));
        }
        let encoded: Vec<_> = files
            .iter()
            .filter_map(|f| f.data_base64.as_ref())
            .collect();
        if encoded.len() > attachments::MAX_IMAGES
            || encoded
                .iter()
                .map(|data| {
                    data.len() / 4 * 3 - data.bytes().rev().take_while(|c| *c == b'=').count()
                })
                .sum::<usize>()
                > attachments::MAX_TOTAL_IMAGE_BYTES
        {
            return Err(zest_core::HarnessError::Other(
                "A message can include up to 8 images totaling 16 MiB".into(),
            ));
        }
        let count = encoded.len();
        let chat = self.native.as_ref().unwrap();
        let use_steer = steer && self.turn_active;
        let input = if use_steer {
            chat.steer(text, files)?
        } else {
            chat.enqueue(text, files)?
        };
        let start = !self.turn_active && self.pending.is_empty();
        self.pending.push_back(QueuedPrompt {
            id: self.next_prompt_id,
            saved_id: Some(input.id),
            attachments: input.attachments.len(),
            text: input.text,
            images: count,
            steer: use_steer,
        });
        self.next_prompt_id += 1;
        self.files.clear();
        self.note.clear();
        if start {
            self.start_next();
        }
        Ok(())
    }

    pub fn steer_native(&mut self, text: &str, images: &[Arc<Image>], cx: &mut Context<Self>) {
        if !self.turn_active {
            self.submit_native(text, images, cx);
            return;
        }
        if let Err(e) = self.accept_submission_with_target(text, images, true) {
            self.note = e.to_string();
            self.composer.update(cx, |c, cx| {
                c.text = text.into();
                c.sel = text.len()..text.len();
                c.images = images.to_vec();
                cx.notify();
            });
        }
        self.composer
            .update(cx, |c, _| c.has_files = !self.files.is_empty());
        cx.emit(ChatChanged);
        cx.notify();
    }

    pub fn promote_queued_to_steer(&mut self, key: &str, cx: &mut Context<Self>) {
        let Some(chat) = &self.native else { return };
        match chat.promote_to_steer(key) {
            Ok(Some(_)) => {
                if let Some(item) = self
                    .pending
                    .iter_mut()
                    .find(|p| p.saved_id.as_deref() == Some(key))
                {
                    item.steer = true;
                }
            }
            Ok(None) => {}
            Err(e) => self.note = e.to_string(),
        }
        cx.notify();
    }

    pub fn submit_native(&mut self, text: &str, images: &[Arc<Image>], cx: &mut Context<Self>) {
        if text.trim().eq_ignore_ascii_case("/model") {
            self.composer.update(cx, |c, cx| {
                c.images = images.to_vec();
                cx.notify();
            });
            cx.emit(ChooseModel(None));
            return;
        }
        if let Some(question) = zest_core::commands::btw_question(text) {
            self.composer.update(cx, |c, cx| {
                c.images = images.to_vec();
                cx.notify();
            });
            self.ask_side(question, cx);
            return;
        }
        if let Some(goal_cmd) = zest_core::parse_goal_command(text) {
            match goal_cmd {
                zest_core::GoalCommand::Status => {
                    if let Some(chat) = &self.native {
                        let guard = chat.thread.lock().unwrap();
                        self.note = match &guard.active_goal {
                            Some(g) if g.paused => format!("Active goal (paused): {}", g.criteria),
                            Some(g) => format!("Active goal: {}", g.criteria),
                            None => "No active goal. Send /goal <criteria> to set one.".into(),
                        };
                    }
                    self.composer.update(cx, |c, cx| {
                        c.images = images.to_vec();
                        cx.notify();
                    });
                    cx.notify();
                    return;
                }
                zest_core::GoalCommand::Clear => {
                    if let Some(chat) = &self.native {
                        let _ = chat.edit(|t| {
                            t.active_goal = None;
                            Ok(())
                        });
                    }
                    if self.turn_active {
                        self.stop(cx);
                    }
                    self.note = "Cleared active goal.".into();
                    self.composer.update(cx, |c, cx| {
                        c.images = images.to_vec();
                        cx.notify();
                    });
                    cx.emit(ChatChanged);
                    cx.notify();
                    return;
                }
                zest_core::GoalCommand::Pause => {
                    if let Some(chat) = &self.native {
                        let has_goal = chat
                            .edit(|t| {
                                if let Some(g) = t.active_goal.as_mut() {
                                    g.paused = true;
                                    Ok(true)
                                } else {
                                    Ok(false)
                                }
                            })
                            .unwrap_or(false);
                        if has_goal {
                            if self.turn_active {
                                self.stop(cx);
                            }
                            self.note = "Paused active goal. Send /goal resume to continue.".into();
                        } else {
                            self.note = "No active goal to pause.".into();
                        }
                    }
                    self.composer.update(cx, |c, cx| {
                        c.images = images.to_vec();
                        cx.notify();
                    });
                    cx.emit(ChatChanged);
                    cx.notify();
                    return;
                }
                zest_core::GoalCommand::Resume => {
                    if let Some(chat) = &self.native {
                        let resumed = chat
                            .edit(|t| {
                                if let Some(g) = t.active_goal.as_mut() {
                                    g.paused = false;
                                    Ok(true)
                                } else {
                                    Ok(false)
                                }
                            })
                            .unwrap_or(false);
                        if !resumed {
                            self.note = "No active goal to resume.".into();
                            cx.notify();
                            return;
                        }
                    }
                    if let Err(e) =
                        self.accept_submission("Continue working toward the active goal.", images)
                    {
                        self.note = e.to_string();
                    }
                    self.composer
                        .update(cx, |c, _| c.has_files = !self.files.is_empty());
                    cx.emit(ChatChanged);
                    cx.notify();
                    return;
                }
                zest_core::GoalCommand::Set(criteria) => {
                    if let Some(chat) = &self.native {
                        let criteria = criteria.to_string();
                        let _ = chat.edit(|t| {
                            t.active_goal = Some(zest_core::ThreadGoal {
                                criteria,
                                paused: false,
                            });
                            Ok(())
                        });
                    }
                }
            }
        }
        if let Err(e) = self.accept_submission(text, images) {
            self.note = e.to_string();
            self.composer.update(cx, |c, cx| {
                c.text = text.into();
                c.sel = text.len()..text.len();
                c.images = images.to_vec();
                cx.notify();
            });
        }
        self.composer
            .update(cx, |c, _| c.has_files = !self.files.is_empty());
        cx.emit(ChatChanged);
        cx.notify();
    }

    pub fn respond(&mut self, response: Response, cx: &mut Context<Self>) {
        if let Some(card) = self.cards.pop_front() {
            let _ = card.reply.send(response);
            #[cfg(windows)]
            self.sync_computer_card();
        }
        self.decision_input.update(cx, |c, cx| {
            c.text.clear();
            c.sel = 0..0;
            c.marked = None;
            c.images.clear();
            cx.notify();
        });
        cx.notify();
    }

    /// Prepares and attaches local file paths (from the file picker or Explorer copy-paste).
    pub fn attach_paths(&mut self, paths: Vec<std::path::PathBuf>, cx: &mut Context<Self>) {
        if paths.is_empty() {
            return;
        }
        cx.spawn(async move |this, cx| {
            let files = cx
                .background_executor()
                .spawn(async move { attachments::prepare_paths(&paths) })
                .await;
            let _ = this.update(cx, |root, cx| {
                for f in files {
                    if f.status == "done" {
                        root.files.push(native::prepared(f));
                    } else {
                        root.note = format!("{}: {}", f.name, f.detail);
                    }
                }
                root.composer.update(cx, |c, cx| {
                    c.has_files = !root.files.is_empty();
                    cx.notify();
                });
                cx.notify();
            });
        })
        .detach();
    }

    fn pick_files(&mut self, cx: &mut Context<Self>) {
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("Attach files".into()),
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = paths.await else {
                return;
            };
            let _ = this.update(cx, |root, cx| root.attach_paths(paths, cx));
        })
        .detach();
    }

    pub fn native_controls(&self, cx: &mut Context<Self>) -> impl IntoElement {
        use crate::theme::{self, Icon};
        use crate::ui::{self, Variant};
        let mut panel = div().flex().flex_col().gap_2();
        if let Some(card) = self.cards.front() {
            let mut box_ = ui::card().p_3().flex().flex_col().gap_2().text_size(px(13.));
            match &card.request {
                Request::Approval {
                    title,
                    preview,
                    allow_session,
                    ..
                } => {
                    box_ = box_
                        .child(card_heading(Icon::ShieldCheck, theme::WARNING, title.clone()))
                        .child(
                            div()
                                .id("approval-preview")
                                .max_h(px(210.))
                                .overflow_y_scroll()
                                .rounded(px(8.))
                                .border_1()
                                .border_color(rgb(theme::border()))
                                .bg(rgb(crate::theme::input_bg()))
                                .p(px(10.))
                                .font_family(MONO)
                                .text_size(px(12.))
                                .text_color(rgb(theme::secondary_foreground()))
                                .child(preview.clone()),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_wrap()
                                .gap_2()
                                .child(ui::button("allow-once", Variant::Primary, Some(Icon::Check), "Allow once", cx.listener(|r, _, _, cx| r.respond(Response::Allow, cx))))
                                .when(*allow_session, |d| {
                                    d.child(ui::button("allow-session", Variant::Outline, None, "Allow for session", cx.listener(|r, _, _, cx| r.respond(Response::AllowSession, cx))))
                                })
                                .child(ui::button("deny", Variant::Ghost, Some(Icon::X), "Deny", cx.listener(|r, _, _, cx| r.respond(Response::Deny, cx)))),
                        );
                }
                Request::Question {
                    prompt,
                    choices,
                    multiple,
                } => {
                    box_ = box_.child(card_heading(Icon::CircleQuestionMark, theme::link(), prompt.clone()));
                    let mut buttons = div().flex().flex_wrap().gap(px(6.));
                    for (index, choice) in choices.iter().enumerate() {
                        let choice = choice.clone();
                        let multi = *multiple;
                        let picked = card.selected.contains(&choice);
                        let label = if picked { format!("✓ {choice}") } else { choice.clone() };
                        buttons = buttons.child(ui::wrapping(ui::button(
                            ("choice", index),
                            if picked { Variant::Secondary } else { Variant::Outline },
                            None,
                            label,
                            cx.listener(move |r, _, _, cx| {
                                if multi {
                                    let picks = &mut r.cards.front_mut().unwrap().selected;
                                    if picks.contains(&choice) {
                                        picks.retain(|s| s != &choice);
                                    } else {
                                        picks.push(choice.clone());
                                    }
                                    cx.notify();
                                } else {
                                    r.respond(Response::Answer(vec![choice.clone()]), cx);
                                }
                            }),
                        )));
                    }
                    if *multiple && !card.selected.is_empty() {
                        buttons = buttons.child(ui::button("answer", Variant::Primary, None, "Submit choices", cx.listener(|r, _, _, cx| {
                            let answers = r.cards.front().unwrap().selected.clone();
                            r.respond(Response::Answer(answers), cx);
                        })));
                    }
                    box_ = box_
                        .child(buttons)
                        .child(self.decision_input.clone())
                        .child(div().flex().child(ui::button("dismiss-question", Variant::Ghost, None, "Dismiss", cx.listener(|r, _, _, cx| r.respond(Response::Deny, cx))).aria_label("Dismiss question")));
                }
            }
            panel = panel.child(box_);
        }
        if !self.note.is_empty() {
            panel = panel.child(
                ui::card()
                    .px_3()
                    .py_2()
                    .flex()
                    .items_center()
                    .gap_2()
                    .text_size(px(13.))
                    .child(theme::icon(Icon::CircleAlert, 14.).text_color(rgb(theme::WARNING)))
                    .child(div().flex_1().min_w_0().child(self.note.clone()))
                    .child(ui::icon_button_xs("dismiss-notice", Icon::X, "Dismiss", cx.listener(|r, _, _, cx| {
                        r.note.clear();
                        cx.notify();
                    }))),
            );
        }
        panel
    }

    /// Recounts changed lines since the chat's start commit in the background.
    pub fn refresh_git_stats(&mut self, cx: &mut Context<Self>) {
        let Some(chat) = &self.native else { return };
        let path = chat.project.path.clone();
        let start = chat
            .thread
            .lock()
            .unwrap()
            .git_context
            .as_ref()
            .and_then(|g| g.start_commit.clone());
        let task = crate::native::executor().spawn(async move {
            let stats = zest_core::workspace_changes::diff_stats(&path, start.as_deref()).await;
            let branch = tokio::task::spawn_blocking(move || {
                zest_core::worktree_chat::chat_git_baseline(&path).and_then(|(_, branch)| branch)
            })
            .await
            .ok()
            .flatten();
            (stats, branch)
        });
        cx.spawn(async move |this, cx| {
            if let Ok((stats, branch)) = task.await {
                let _ = this.update(cx, |root, cx| {
                    root.git_stats = Some(stats);
                    root.checkout_branch = branch;
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// The card above the composer with the project, branch, changed lines and linked pull
    /// request (the branch strip above the composer).
    pub fn branch_strip(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        use crate::theme::{self, Icon, alpha};
        let chat = self.native.as_ref()?;
        // Shown only with changed lines and not during a turn; a dismissal
        // lasts until the counts move.
        let stats = self.git_stats.filter(|s| s.changed_files > 0 && s.additions + s.deletions > 0)?;
        if self.turn_active || self.strip_hidden == Some(stats) {
            return None;
        }
        let (branch, pr) = {
            let thread = chat.thread.lock().unwrap();
            let git = thread.git_context.as_ref();
            (
                git.and_then(|g| g.branch.clone()).or_else(|| self.checkout_branch.clone()),
                git.and_then(|g| g.pull_request.as_ref().map(|p| p.number)),
            )
        };
        let name = chat.project.path.file_name().unwrap_or_default().to_string_lossy().to_string();
        Some(
            div()
                .id("branch-strip")
                .role(Role::Button)
                .aria_label("View branch changes in Workbench")
                .tab_index(0)
                .cursor_pointer()
                .flex()
                .items_center()
                .gap_2()
                .py(px(6.))
                .pl(px(10.))
                .pr(px(6.))
                .rounded(px(12.))
                .border_1()
                .border_color(rgb(theme::soft_border()))
                .hover(|s| s.border_color(rgb(theme::border())).bg(rgb(theme::secondary())))
                .bg(rgb(theme::card()))
                .on_click(cx.listener(|_, _, _, cx| cx.emit(ComposerOpenChanges)))
                .child(div().text_size(px(12.)).font_weight(FontWeight::MEDIUM).child(name))
                .when_some(branch, |d, branch| {
                    d.child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .min_w_0()
                            .text_size(px(11.))
                            .text_color(rgb(theme::muted_foreground()))
                            .child(theme::icon(Icon::GitBranch, 12.).opacity(0.7))
                            .child(div().truncate().child(branch)),
                    )
                })
                .child(div().flex_1())
                .child(
                    div()
                        .flex()
                        .gap_1()
                        .px(px(6.))
                        .py(px(2.))
                        .rounded(px(6.))
                        .bg(alpha(theme::secondary(), 0.7))
                        .text_size(px(11.))
                        .child(div().text_color(rgb(theme::primary())).child(format!("+{}", stats.additions)))
                        .child(div().text_color(rgb(theme::destructive())).child(format!("−{}", stats.deletions))),
                )
                .when_some(pr, |d, number| {
                    d.child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .px_2()
                            .py(px(2.))
                            .rounded(px(6.))
                            .border_1()
                            .border_color(rgb(theme::soft_border()))
                            .text_size(px(11.))
                            .text_color(rgb(theme::muted_foreground()))
                            .child(theme::icon(Icon::GitPullRequest, 12.).opacity(0.8))
                            .child(format!("#{number}")),
                    )
                })
                .child(
                    div()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .child(crate::ui::icon_button(
                            "hide-branch-strip",
                            Icon::X,
                            "Hide branch bar",
                            cx.listener(|root, _, _, cx| {
                                cx.stop_propagation();
                                root.strip_hidden = root.git_stats;
                                cx.notify();
                            }),
                        )),
                ),
        )
    }

    /// The row under the composer's text: attach, attached files, model, send or stop.
    pub fn composer_toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        use crate::theme::{self, Icon, alpha};
        use crate::ui;
        let busy = self.turn_active;
        let empty = {
            let c = self.composer.read(cx);
            c.text.trim().is_empty() && c.images.is_empty() && self.files.is_empty()
        };
        let mut left = div().flex().flex_1().min_w_0().flex_wrap().items_center().gap_1().child(ui::icon_button(
            "pick-files",
            Icon::Plus,
            "Attach files",
            cx.listener(|r, _, _, cx| r.pick_files(cx)),
        ));
        #[cfg(windows)]
        if let Some(chat) = &self.native {
            let connected = chat.computer.active();
            let provider = chat.options.lock().unwrap().provider.clone();
            if connected
                || chat.project.demo
                || chat
                    .project
                    .config
                    .providers
                    .get(&provider)
                    .is_some_and(|p| !p.owns_agent_loop())
            {
                left = left.child(ui::icon_button(
                    "computer",
                    Icon::Eye,
                    if connected {
                        "Disconnect computer"
                    } else {
                        "Computer use"
                    },
                    cx.listener(|r, _, _, cx| r.toggle_computer(cx)),
                ));
            }
        }
        for (i, file) in self.files.iter().enumerate() {
            left = left.child(
                div()
                    .id(("file", i))
                    .role(Role::Button)
                    .aria_label(SharedString::from(format!("Remove {}", file.name)))
                    .tab_index(0)
                    .cursor_pointer()
                    .child(ui::pill(Some(Icon::Paperclip), format!("{} ×", file.name)))
                    .on_click(cx.listener(move |r, _, _, cx| {
                        if i < r.files.len() {
                            r.files.remove(i);
                        }
                        r.composer.update(cx, |c, cx| {
                            c.has_files = !r.files.is_empty();
                            cx.notify();
                        });
                        cx.notify();
                    })),
            );
        }
        let model = session_parts(&self.session_label).0;
        let (provider_id, effort, provider_config) = self
            .native
            .as_ref()
            .map(|c| {
                let opts = c.options.lock().unwrap();
                (opts.provider.clone(), opts.effort.clone(), c.project.config.providers.get(&opts.provider).cloned())
            })
            .unwrap_or_default();
        let chip_bounds = self.model_chip.clone();
        let model_label = match effort.as_deref().filter(|e| !e.is_empty()) {
            Some(effort) => format!("{model} · {effort}"),
            None => model,
        };
        // Codex CLI and a ChatGPT account run the same models; the chip says which one this is.
        let provider_name = provider_config
            .as_ref()
            .map(|cfg| crate::workspace::provider_display_name(&provider_id, cfg));
        let chip_name = match &provider_name {
            Some(name) => format!("Model: {model_label}, {name}"),
            None => format!("Model: {model_label}"),
        };
        left = left.child(
            div()
                .id("choose-model")
                .role(Role::Button)
                .aria_label(SharedString::from(chip_name))
                .tab_index(0)
                .cursor_pointer()
                .min_h(px(28.))
                .px(px(8.))
                .flex()
                .items_center()
                .gap(px(6.))
                .rounded(px(6.))
                .text_size(px(12.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(rgb(crate::theme::model_text()))
                .hover(|s| s.bg(alpha(theme::secondary(), 0.7)))
                .relative()
                .child(
                    canvas(
                        move |bounds, window, _| {
                            // The picker anchors to this; draw again when the chip has moved.
                            if chip_bounds.replace(Some(bounds)) != Some(bounds) {
                                window.refresh();
                            }
                        },
                        |_, _, _, _| {},
                    )
                    .absolute()
                    .size_full(),
                )
                .child(theme::provider_icon_for(&provider_id, provider_config.as_ref(), 14.))
                .child(div().max_w(px(220.)).truncate().child(model_label))
                .when_some(provider_name, |d, name| {
                    d.child(
                        div()
                            .flex_none()
                            .font_weight(FontWeight::NORMAL)
                            .text_color(rgb(theme::muted_foreground()))
                            .child(name),
                    )
                })
                .child(theme::icon(Icon::ChevronDown, 12.).opacity(0.6))
                .on_click(cx.listener(|_, event: &ClickEvent, _, cx| {
                    cx.emit(ChooseModel(Some(event.position())))
                })),
        );
        let send = div()
            .id(if busy { "stop-turn" } else { "send" })
            .role(Role::Button)
            .aria_label(if busy { "Stop response" } else { "Send" })
            .tab_index(0)
            .cursor_pointer()
            .size(px(28.))
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .rounded_full()
            .bg(rgb(theme::primary()))
            .hover(|s| s.bg(alpha(theme::primary(), 0.8)))
            .when(!busy && empty, |d| d.opacity(0.5))
            .child(theme::icon(if busy { Icon::Square } else { Icon::ArrowUp }, 14.).text_color(rgb(crate::theme::ON_PRIMARY)))
            .on_click(cx.listener(move |r, _, w, cx| {
                if r.turn_active {
                    r.stop(cx);
                } else {
                    r.composer.update(cx, |c, cx| c.send(w, cx));
                }
                w.focus(&r.composer.read(cx).focus.clone(), cx);
            }));
        div()
            .px(px(10.))
            .pb(px(10.))
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .child(left)
            .child(send)
    }

    fn slash_matches(&self, cx: &App) -> Vec<zest_core::commands::SlashCommand> {
        let Some(chat) = self.native.as_ref() else {
            return Vec::new();
        };
        let raw_text = &self.composer.read(cx).text;
        if self.popup_dismissed_text.as_deref() == Some(raw_text.as_str()) {
            return Vec::new();
        }
        let text = raw_text.trim_start();
        let Some(after_slash) = text.strip_prefix('/') else {
            return Vec::new();
        };
        if after_slash.contains(char::is_whitespace) || after_slash.starts_with('/') {
            return Vec::new();
        }
        let query = after_slash.to_ascii_lowercase();
        chat.project
            .list_commands()
            .into_iter()
            .filter(|cmd| {
                query.is_empty()
                    || cmd.name.to_ascii_lowercase().contains(&query)
                    || cmd.description.to_ascii_lowercase().contains(&query)
            })
            .take(8)
            .collect()
    }

    fn mention_matches(&self, cx: &App) -> Option<(usize, usize, Vec<(String, bool)>)> {
        self.native.as_ref()?;
        let (text, cursor) = {
            let c = self.composer.read(cx);
            (c.text.clone(), c.cursor())
        };
        if self.popup_dismissed_text.as_deref() == Some(text.as_str()) {
            return None;
        }
        let (at_start, query) = active_at_mention(&text, cursor)?;
        let matches: Vec<(String, bool)> = filter_mention_paths(&self.mention_paths, query)
            .into_iter()
            .cloned()
            .collect();
        if matches.is_empty() {
            return None;
        }
        Some((at_start, cursor.min(text.len()), matches))
    }

    pub fn active_popup_count(&self, cx: &App) -> usize {
        let slash = self.slash_matches(cx).len();
        if slash > 0 {
            return slash;
        }
        self.mention_matches(cx).map_or(0, |(_, _, m)| m.len())
    }

    pub fn sync_popup_state(&mut self, cx: &mut Context<Self>) {
        let current_text = self.composer.read(cx).text.clone();
        if self.popup_dismissed_text.as_deref() != Some(current_text.as_str()) {
            self.popup_dismissed_text = None;
        }
        let count = self.active_popup_count(cx);
        if count == 0 {
            self.popup_selected = 0;
        } else if self.popup_selected >= count {
            self.popup_selected = 0;
        }
        let active = count > 0;
        if self.composer.read(cx).popup_active != active {
            self.composer.update(cx, |c, _| c.popup_active = active);
        }
    }

    pub fn step_popup_selection(&mut self, delta: i32, cx: &mut Context<Self>) {
        let count = self.active_popup_count(cx);
        if count == 0 {
            return;
        }
        let next = (self.popup_selected as i64 + delta as i64).rem_euclid(count as i64) as usize;
        self.popup_selected = next;
        cx.notify();
    }

    pub fn dismiss_active_popup(&mut self, cx: &mut Context<Self>) {
        self.popup_dismissed_text = Some(self.composer.read(cx).text.clone());
        self.popup_selected = 0;
        self.composer.update(cx, |c, _| c.popup_active = false);
        cx.notify();
    }

    fn apply_slash_command(&mut self, name: &str, cx: &mut Context<Self>) {
        self.popup_selected = 0;
        self.popup_dismissed_text = None;
        if name.eq_ignore_ascii_case("model") {
            self.composer.update(cx, |c, cx| {
                c.text.clear();
                c.sel = 0..0;
                c.popup_active = false;
                cx.notify();
            });
            cx.emit(ChooseModel(None));
            return;
        }
        if name.eq_ignore_ascii_case("compact") {
            self.composer.update(cx, |c, cx| {
                c.text.clear();
                c.sel = 0..0;
                c.popup_active = false;
                cx.notify();
            });
            self.trigger_compact(cx);
            return;
        }
        let filled = format!("/{name} ");
        let len = filled.len();
        self.composer.update(cx, |c, cx| {
            c.text = filled;
            c.sel = len..len;
            c.popup_active = false;
            cx.notify();
        });
        cx.notify();
    }

    fn apply_mention(
        &mut self,
        at_start: usize,
        replace_end: usize,
        rel: &str,
        is_dir: bool,
        cx: &mut Context<Self>,
    ) {
        self.popup_selected = 0;
        self.popup_dismissed_text = None;
        let insertion = if is_dir {
            format!("@{rel}/ ")
        } else {
            format!("@{rel} ")
        };
        self.composer.update(cx, |c, cx| {
            if at_start <= replace_end
                && replace_end <= c.text.len()
                && c.text.is_char_boundary(at_start)
                && c.text.is_char_boundary(replace_end)
            {
                c.text.replace_range(at_start..replace_end, &insertion);
                let next = at_start + insertion.len();
                c.sel = next..next;
                c.reversed = false;
                c.marked = None;
                c.popup_active = false;
                cx.notify();
            }
        });
        cx.notify();
    }

    pub fn accept_active_popup(&mut self, cx: &mut Context<Self>) {
        let slash = self.slash_matches(cx);
        if !slash.is_empty() {
            let idx = self.popup_selected.min(slash.len() - 1);
            let name = slash[idx].name.clone();
            self.apply_slash_command(&name, cx);
            return;
        }
        if let Some((at_start, replace_end, matches)) = self.mention_matches(cx) {
            let idx = self.popup_selected.min(matches.len() - 1);
            let (rel, is_dir) = matches[idx].clone();
            self.apply_mention(at_start, replace_end, &rel, is_dir, cx);
        }
    }

    /// Slash command autocomplete popup shown above the composer when typing `/...`.
    pub fn slash_popup(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        use crate::theme::{self, alpha};
        let matches = self.slash_matches(cx);
        if matches.is_empty() {
            return None;
        }
        let selected = self.popup_selected.min(matches.len() - 1);
        let mut list = div()
            .id("slash-command-menu")
            .rounded(px(10.))
            .border_1()
            .border_color(rgb(theme::border()))
            .bg(rgb(theme::popover()))
            .shadow_lg()
            .p_1()
            .flex()
            .flex_col()
            .gap(px(2.));
        for (i, cmd) in matches.into_iter().enumerate() {
            let name = cmd.name.clone();
            let is_selected = i == selected;
            let kind_label = match cmd.kind {
                zest_core::commands::SlashKind::Builtin => "built-in",
                zest_core::commands::SlashKind::Skill => "skill",
                zest_core::commands::SlashKind::Mcp => "mcp",
            };
            list = list.child(
                div()
                    .id(SharedString::from(format!("slash-cmd-{i}")))
                    .role(Role::Button)
                    .tab_index(0)
                    .cursor_pointer()
                    .px(px(10.))
                    .py(px(6.))
                    .rounded(px(6.))
                    .when(is_selected, |d| d.bg(alpha(theme::primary(), 0.16)))
                    .hover(|s| s.bg(alpha(theme::secondary(), 0.8)))
                    .flex()
                    .items_center()
                    .gap_2()
                    .on_click(cx.listener(move |root, _, window, cx| {
                        root.apply_slash_command(&name, cx);
                        window.focus(&root.composer.read(cx).focus.clone(), cx);
                    }))
                    .child(
                        div()
                            .font_family(MONO)
                            .text_size(px(12.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(theme::foreground()))
                            .child(format!("/{}", cmd.name)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(11.5))
                            .text_color(rgb(theme::muted_foreground()))
                            .child(cmd.description),
                    )
                    .child(
                        div()
                            .flex_none()
                            .text_size(px(10.))
                            .text_color(rgb(if is_selected { theme::primary() } else { theme::faint() }))
                            .child(if is_selected { "Tab ↵" } else { kind_label }),
                    ),
            );
        }
        Some(list.into_any_element())
    }

    /// Indexes project-relative files and folders in the background for `@` mention autocomplete.
    pub fn refresh_mention_paths(&mut self, cx: &mut Context<Self>) {
        let Some(chat) = &self.native else { return };
        let root_path = chat.project.path.clone();
        cx.spawn(async move |this, cx| {
            let paths = cx
                .background_executor()
                .spawn(async move { collect_workspace_paths(&root_path) })
                .await;
            let _ = this.update(cx, |root, cx| {
                root.mention_paths = Arc::new(paths);
                root.sync_popup_state(cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// Fuzzy `@file` / `@folder` autocomplete popup shown above the composer while typing `@...`.
    pub fn mention_popup(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        use crate::theme::{self, Icon, alpha};
        let (at_start, replace_end, matches) = self.mention_matches(cx)?;
        let selected = self.popup_selected.min(matches.len() - 1);
        let mut list = div()
            .id("mention-menu")
            .rounded(px(10.))
            .border_1()
            .border_color(rgb(theme::border()))
            .bg(rgb(theme::popover()))
            .shadow_lg()
            .p_1()
            .flex()
            .flex_col()
            .gap(px(2.));
        for (i, (rel_owned, is_dir)) in matches.into_iter().enumerate() {
            let is_selected = i == selected;
            let display = if is_dir {
                format!("{rel_owned}/")
            } else {
                rel_owned.clone()
            };
            list = list.child(
                div()
                    .id(SharedString::from(format!("mention-item-{i}")))
                    .role(Role::Button)
                    .aria_label(SharedString::from(format!("Mention {display}")))
                    .tab_index(0)
                    .cursor_pointer()
                    .px(px(10.))
                    .py(px(6.))
                    .rounded(px(6.))
                    .when(is_selected, |d| d.bg(alpha(theme::primary(), 0.16)))
                    .hover(|s| s.bg(alpha(theme::secondary(), 0.8)))
                    .flex()
                    .items_center()
                    .gap_2()
                    .on_click(cx.listener(move |root, _, window, cx| {
                        root.apply_mention(at_start, replace_end, &rel_owned, is_dir, cx);
                        window.focus(&root.composer.read(cx).focus.clone(), cx);
                    }))
                    .child(
                        theme::icon(if is_dir { Icon::Folder } else { Icon::FileText }, 13.)
                            .text_color(rgb(theme::muted_foreground())),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .font_family(MONO)
                            .text_size(px(12.))
                            .text_color(rgb(theme::foreground()))
                            .child(display),
                    )
                    .when(is_selected || is_dir, |d| {
                        d.child(
                            div()
                                .flex_none()
                                .text_size(px(10.))
                                .text_color(rgb(if is_selected { theme::primary() } else { theme::faint() }))
                                .child(if is_selected { "Tab ↵" } else { "folder" }),
                        )
                    }),
            );
        }
        Some(list.into_any_element())
    }

    /// Clean empty-state welcome card for a brand-new chat with quick starter prompts.
    pub fn empty_welcome(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        use crate::theme::{self, Icon, alpha};
        let chat = self.native.as_ref()?;
        if !self.msgs.is_empty() || self.turn_active {
            return None;
        }
        let project_name = chat
            .project
            .path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| "Workspace".into());
        let branch = {
            let thread = chat.thread.lock().unwrap();
            thread
                .git_context
                .as_ref()
                .and_then(|g| g.branch.clone())
                .or_else(|| self.checkout_branch.clone())
        };
        const STARTERS: &[(&str, &str)] = &[
            ("Explain this project", "Give me a concise overview of this project's architecture and key entry points."),
            ("Review git changes", "Inspect the current git changes and flag any bugs, edge cases, or missing tests."),
            ("Find issues or TODOs", "Scan the codebase for risky areas, subtle bugs, or unfinished TODOs worth fixing."),
        ];
        let mut chips = div().flex().flex_wrap().justify_center().gap_2();
        for (idx, (label, prompt)) in STARTERS.iter().enumerate() {
            let prompt_text = (*prompt).to_string();
            chips = chips.child(
                div()
                    .id(SharedString::from(format!("welcome-starter-{idx}")))
                    .role(Role::Button)
                    .aria_label(*label)
                    .tab_index(0)
                    .cursor_pointer()
                    .px_3()
                    .py(px(7.))
                    .rounded(px(999.))
                    .border_1()
                    .border_color(rgb(theme::border()))
                    .bg(rgb(theme::card()))
                    .hover(|s| s.bg(alpha(theme::secondary(), 0.85)).border_color(rgb(theme::primary())))
                    .text_size(px(12.))
                    .text_color(rgb(theme::foreground()))
                    .child(*label)
                    .on_click(cx.listener(move |root, _, window, cx| {
                        let len = prompt_text.len();
                        root.composer.update(cx, |c, cx| {
                            c.text = prompt_text.clone();
                            c.sel = len..len;
                            c.reversed = false;
                            c.marked = None;
                            cx.notify();
                        });
                        window.focus(&root.composer.read(cx).focus.clone(), cx);
                    })),
            );
        }
        Some(
            div()
                .size_full()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .px_6()
                .pb_10()
                .child(
                    div()
                        .max_w(px(520.))
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap_3()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(
                                    div()
                                        .text_size(px(20.))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(rgb(theme::foreground()))
                                        .child(project_name),
                                )
                                .when_some(branch, |d, b| {
                                    d.child(crate::ui::pill(Some(Icon::GitBranch), b))
                                }),
                        )
                        .child(
                            div()
                                .text_size(px(13.))
                                .text_color(rgb(theme::muted_foreground()))
                                .child("Ask about this project, type @ to mention files, or / for commands."),
                        )
                        .child(div().pt_2().child(chips)),
                )
                .into_any_element(),
        )
    }

    /// The interactive status line under the composer card: project, branch, PR,
    /// model, approval mode dropdown, and context usage popover.
    pub fn status_row(&self, cx: &mut Context<Self>) -> impl IntoElement {
        use crate::theme::{self, Icon, alpha};
        let mut left = div().flex().items_center().gap_2().min_w_0();
        let mut right = div().flex().items_center().gap_1();
        if let Some(chat) = &self.native {
            let name = chat
                .project
                .path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string();
            left = left.child(
                div()
                    .id("status-folder")
                    .role(Role::Button)
                    .aria_label("Open project folder")
                    .tab_index(0)
                    .cursor_pointer()
                    .min_h(px(24.))
                    .px(px(6.))
                    .rounded(px(6.))
                    .flex()
                    .items_center()
                    .gap_1()
                    .hover(|s| s.bg(alpha(theme::secondary(), 0.8)).text_color(rgb(theme::foreground())))
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(ComposerOpenFolder)))
                    .child(theme::icon(Icon::FolderOpen, 12.).opacity(0.75))
                    .child(name),
            );
            let thread = chat.thread.lock().unwrap();
            let branch = thread
                .git_context
                .as_ref()
                .and_then(|g| g.branch.clone())
                .or_else(|| self.checkout_branch.clone());
            if let Some(branch) = branch {
                left = left.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1()
                        .child(theme::icon(Icon::GitBranch, 12.))
                        .child(branch),
                );
            }
            if let Some(git) = &thread.git_context {
                if let Some(pr) = &git.pull_request {
                    left = left.child(
                        div()
                            .id("status-pr")
                            .role(Role::Button)
                            .aria_label("Open pull request")
                            .tab_index(0)
                            .cursor_pointer()
                            .min_h(px(24.))
                            .px(px(6.))
                            .rounded(px(6.))
                            .flex()
                            .items_center()
                            .gap_1()
                            .hover(|s| {
                                s.bg(alpha(theme::secondary(), 0.8))
                                    .text_color(rgb(theme::foreground()))
                            })
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(ComposerOpenPr)))
                            .child(theme::icon(Icon::GitPullRequest, 12.))
                            .child(format!("#{}", pr.number)),
                    );
                }
            }
            if let Some(goal) = &thread.active_goal {
                let summary = zest_core::truncate_chars(&goal.criteria, 32);
                let label = if goal.paused {
                    format!("Goal (paused): {summary}")
                } else {
                    format!("Goal: {summary}")
                };
                left = left.child(
                    div()
                        .id("status-goal")
                        .px(px(6.))
                        .rounded(px(6.))
                        .text_color(rgb(if goal.paused {
                            theme::muted_foreground()
                        } else {
                            theme::link()
                        }))
                        .child(label),
                );
            }
            drop(thread);
            let mode = chat.policy.lock().unwrap().mode();
            let (label, color) = match mode {
                zest_core::ApprovalMode::Manual => ("Ask", theme::muted_foreground()),
                zest_core::ApprovalMode::AcceptEdits => ("Accept edits", theme::muted_foreground()),
                zest_core::ApprovalMode::Plan => ("Plan", theme::link()),
                zest_core::ApprovalMode::Auto => ("Auto", theme::muted_foreground()),
                zest_core::ApprovalMode::Bypass => ("Bypass", theme::destructive()),
            };
            right = right.child(
                div()
                    .id("approval-mode")
                    .role(Role::Button)
                    .aria_label(SharedString::from(format!("Approval mode: {label}")))
                    .tab_index(0)
                    .cursor_pointer()
                    .min_h(px(24.))
                    .px(px(6.))
                    .flex()
                    .items_center()
                    .gap_1()
                    .rounded(px(6.))
                    .text_color(rgb(color))
                    .hover(|s| s.bg(alpha(theme::secondary(), 0.8)))
                    .on_click(cx.listener(|_, event: &ClickEvent, _, cx| {
                        cx.emit(ChooseMode(event.position()));
                    }))
                    .child(theme::icon(Icon::Shield, 12.).text_color(rgb(color)))
                    .child(label),
            );
        }
        let (model, context) = session_parts(&self.session_label);
        if !self.session_label.is_empty() {
            left = left.child(format!("· {model}"));
        }
        if let Some((percent, remaining)) = context {
            right = right.child(
                div()
                    .id("context-usage")
                    .role(Role::Button)
                    .aria_label("Context usage")
                    .tab_index(0)
                    .cursor_pointer()
                    .min_h(px(24.))
                    .px(px(6.))
                    .rounded(px(6.))
                    .flex()
                    .items_center()
                    .gap_1()
                    .hover(|s| {
                        s.bg(alpha(theme::secondary(), 0.8))
                            .text_color(rgb(theme::foreground()))
                    })
                    .on_click(cx.listener(|_, event: &ClickEvent, _, cx| {
                        cx.emit(ShowContext(event.position()));
                    }))
                    .child(theme::icon(Icon::CircleDot, 12.).text_color(rgb(theme::primary())))
                    .child(format!("{percent} · {remaining} left")),
            );
        }
        div()
            .mt_2()
            .px_1()
            .flex()
            .items_center()
            .justify_between()
            .text_size(px(11.))
            .text_color(rgb(crate::theme::muted_foreground()))
            .child(left)
            .child(right)
    }
}
