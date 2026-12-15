//! Hunk-level reading of one file's unified diff, for reviewing changes a hunk at a time.
//!
//! [`parse_file_patch`] splits a file's patch into hunks with old and new line numbers and a
//! stable id, [`split_rows`] pairs the lines for a side-by-side view, [`changed_span`] finds the
//! part of an edited line that actually changed, and [`revert_patch`] builds the patch whose
//! reverse takes chosen hunks back out of the working tree. Nothing here runs Git; see
//! [`crate::workspace_changes::revert_hunks`] for that.

use std::ops::Range;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineKind {
    Context,
    Added,
    Removed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HunkLine {
    pub kind: LineKind,
    /// Line number on the old side; `None` for an added line.
    pub old: Option<u32>,
    /// Line number on the new side; `None` for a removed line.
    pub new: Option<u32>,
    /// The line without its `+`/`-`/space marker or line ending.
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hunk {
    /// Names this hunk by its file, section and lines, so the same change keeps its id across
    /// reloads, even after reverting an earlier hunk moves it, while an edited hunk gets a new
    /// one. Identical hunks in one file are numbered apart.
    pub id: String,
    /// The function or section Git names after the `@@` range; empty when it names none.
    pub section: String,
    pub old_start: u32,
    pub old_len: u32,
    pub new_start: u32,
    pub new_len: u32,
    pub lines: Vec<HunkLine>,
    /// Whether the body holds every line its header counts. A hunk cut short by a truncated
    /// patch can be shown but not reverted.
    pub complete: bool,
    raw: String,
}

impl Hunk {
    pub fn additions(&self) -> usize {
        self.lines
            .iter()
            .filter(|line| line.kind == LineKind::Added)
            .count()
    }

    pub fn deletions(&self) -> usize {
        self.lines
            .iter()
            .filter(|line| line.kind == LineKind::Removed)
            .count()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilePatch {
    pub path: String,
    pub hunks: Vec<Hunk>,
    header: Vec<String>,
}

/// Splits one file's section of a unified diff (from `diff --git` up to the next file) into
/// hunks. Lines past a hunk's counted length, such as a truncation notice, are not part of it,
/// and an `@@` line without a range (a redacted file's placeholder) starts no hunk.
pub fn parse_file_patch(path: &str, patch: &str) -> FilePatch {
    let mut header = Vec::new();
    let mut hunks: Vec<Hunk> = Vec::new();
    let mut open: Option<(Hunk, u32, u32)> = None;
    for line in patch.split_inclusive('\n') {
        let bare = line.trim_end_matches(['\n', '\r']);
        if let Some(range) = parse_range(bare) {
            if let Some((hunk, ..)) = open.take() {
                hunks.push(finish(path, hunk));
            }
            let (old_start, old_len, new_start, new_len, section) = range;
            let hunk = Hunk {
                id: String::new(),
                section,
                old_start,
                old_len,
                new_start,
                new_len,
                lines: Vec::new(),
                complete: false,
                raw: line.to_string(),
            };
            open = Some((hunk, old_start, new_start));
            continue;
        }
        let Some((hunk, old_no, new_no)) = open.as_mut() else {
            header.push(line.to_string());
            continue;
        };
        if bare.starts_with('\\') {
            // "\ No newline at end of file" belongs to the line before it.
            if !hunk.lines.is_empty() {
                hunk.raw.push_str(line);
            }
            continue;
        }
        let old_seen = hunk
            .lines
            .iter()
            .filter(|l| l.kind != LineKind::Added)
            .count() as u32;
        let new_seen = hunk
            .lines
            .iter()
            .filter(|l| l.kind != LineKind::Removed)
            .count() as u32;
        let kind = match bare.chars().next() {
            Some('+') if new_seen < hunk.new_len => LineKind::Added,
            Some('-') if old_seen < hunk.old_len => LineKind::Removed,
            // Some tools strip the space from an empty context line.
            Some(' ') | None if old_seen < hunk.old_len && new_seen < hunk.new_len => {
                LineKind::Context
            }
            _ => continue,
        };
        let text = bare.get(1..).unwrap_or_default().to_string();
        let (old, new) = match kind {
            LineKind::Context => (Some(*old_no), Some(*new_no)),
            LineKind::Added => (None, Some(*new_no)),
            LineKind::Removed => (Some(*old_no), None),
        };
        if old.is_some() {
            *old_no += 1;
        }
        if new.is_some() {
            *new_no += 1;
        }
        hunk.lines.push(HunkLine {
            kind,
            old,
            new,
            text,
        });
        hunk.raw.push_str(line);
        if !line.ends_with('\n') {
            hunk.raw.push('\n');
        }
    }
    if let Some((hunk, ..)) = open {
        hunks.push(finish(path, hunk));
    }
    number_repeats(&mut hunks);
    FilePatch {
        path: path.to_string(),
        hunks,
        header,
    }
}

fn finish(path: &str, mut hunk: Hunk) -> Hunk {
    let old_seen = hunk
        .lines
        .iter()
        .filter(|l| l.kind != LineKind::Added)
        .count() as u32;
    let new_seen = hunk
        .lines
        .iter()
        .filter(|l| l.kind != LineKind::Removed)
        .count() as u32;
    hunk.complete = old_seen == hunk.old_len && new_seen == hunk.new_len;
    // The `@@` line numbers are left out, so reverting one hunk does not rename the hunks
    // after it; so are line endings, which the patch on screen has lost and the one read back
    // from Git for a revert still has.
    let mut key = blake3::Hasher::new();
    key.update(path.as_bytes());
    key.update(b"\0");
    key.update(hunk.section.as_bytes());
    for line in hunk.raw.lines().skip(1) {
        key.update(b"\n");
        key.update(line.trim_end_matches('\r').as_bytes());
    }
    hunk.id = key.finalize().to_hex()[..16].to_string();
    hunk
}

/// Numbers repeats of the same hunk in a file (`id`, `id-2`, ...) so every id names one hunk.
fn number_repeats(hunks: &mut [Hunk]) {
    let mut seen = std::collections::HashMap::<String, usize>::new();
    for hunk in hunks {
        let count = seen.entry(hunk.id.clone()).or_default();
        *count += 1;
        if *count > 1 {
            hunk.id = format!("{}-{count}", hunk.id);
        }
    }
}

/// Reads `@@ -a,b +c,d @@ section`, where a missing count means 1.
fn parse_range(line: &str) -> Option<(u32, u32, u32, u32, String)> {
    let rest = line.strip_prefix("@@ -")?;
    let (ranges, section) = rest.split_once(" @@")?;
    let (old, new) = ranges.split_once(" +")?;
    let span = |value: &str| -> Option<(u32, u32)> {
        match value.split_once(',') {
            Some((start, len)) => Some((start.parse().ok()?, len.parse().ok()?)),
            None => Some((value.parse().ok()?, 1)),
        }
    };
    let (old_start, old_len) = span(old)?;
    let (new_start, new_len) = span(new)?;
    Some((
        old_start,
        old_len,
        new_start,
        new_len,
        section.trim().to_string(),
    ))
}

/// Pairs a hunk's lines into side-by-side rows: context on both sides, and each run of removed
/// lines beside the run of added lines that follows it, the shorter side padded with `None`.
pub fn split_rows(lines: &[HunkLine]) -> Vec<(Option<&HunkLine>, Option<&HunkLine>)> {
    let mut rows = Vec::new();
    let mut index = 0;
    while index < lines.len() {
        if lines[index].kind == LineKind::Context {
            rows.push((Some(&lines[index]), Some(&lines[index])));
            index += 1;
            continue;
        }
        let removed_start = index;
        while index < lines.len() && lines[index].kind == LineKind::Removed {
            index += 1;
        }
        let added_start = index;
        while index < lines.len() && lines[index].kind == LineKind::Added {
            index += 1;
        }
        let removed = &lines[removed_start..added_start];
        let added = &lines[added_start..index];
        for row in 0..removed.len().max(added.len()) {
            rows.push((removed.get(row), added.get(row)));
        }
    }
    rows
}

/// For each removed line that was edited in place, the index of the added line that replaced
/// it, by position within a removed-then-added run.
pub fn edit_pairs(lines: &[HunkLine]) -> Vec<(usize, usize)> {
    let mut pairs = Vec::new();
    let mut index = 0;
    while index < lines.len() {
        if lines[index].kind != LineKind::Removed {
            index += 1;
            continue;
        }
        let removed_start = index;
        while index < lines.len() && lines[index].kind == LineKind::Removed {
            index += 1;
        }
        let added_start = index;
        while index < lines.len() && lines[index].kind == LineKind::Added {
            index += 1;
        }
        let count = (added_start - removed_start).min(index - added_start);
        pairs.extend((0..count).map(|offset| (removed_start + offset, added_start + offset)));
    }
    pairs
}

/// The changed middle of a line edited in place: the byte ranges of `old` and `new` left after
/// their common start and end. `None` when the lines share neither, because marking the whole
/// line says nothing the line's colour does not.
pub fn changed_span(old: &str, new: &str) -> Option<(Range<usize>, Range<usize>)> {
    if old == new {
        return None;
    }
    let prefix: usize = old
        .chars()
        .zip(new.chars())
        .take_while(|(a, b)| a == b)
        .map(|(a, _)| a.len_utf8())
        .sum();
    let suffix: usize = old[prefix..]
        .chars()
        .rev()
        .zip(new[prefix..].chars().rev())
        .take_while(|(a, b)| a == b)
        .map(|(a, _)| a.len_utf8())
        .sum();
    if prefix == 0 && suffix == 0 {
        return None;
    }
    Some((prefix..old.len() - suffix, prefix..new.len() - suffix))
}

/// The patch whose reverse (`git apply -R`) takes the hunks named by `ids` out of the working
/// tree and leaves the file's other hunks in place. `None` when an id is not in this file, a
/// named hunk is incomplete, or none is named.
///
/// A new or deleted file keeps its own header, so reverting it removes or restores the file.
/// Anything else gets a plain header on its current path, so reverting a hunk of a renamed file
/// or one whose mode changed undoes the hunk and not the rename or the mode.
pub fn revert_patch(file: &FilePatch, ids: &[String]) -> Option<String> {
    if ids.is_empty() {
        return None;
    }
    let chosen: Vec<&Hunk> = file
        .hunks
        .iter()
        .filter(|hunk| ids.contains(&hunk.id))
        .collect();
    if chosen.len() != ids.len() || chosen.iter().any(|hunk| !hunk.complete) {
        return None;
    }
    let whole_file = file
        .header
        .iter()
        .any(|line| line.starts_with("new file mode") || line.starts_with("deleted file mode"));
    let mut patch = String::new();
    if whole_file {
        for line in &file.header {
            patch.push_str(line);
            if !line.ends_with('\n') {
                patch.push('\n');
            }
        }
    } else {
        let target = file
            .header
            .iter()
            .find_map(|line| line.strip_prefix("+++ "))?
            .trim_end_matches(['\n', '\r']);
        let source = if let Some(rest) = target.strip_prefix("\"b/") {
            format!("\"a/{rest}")
        } else {
            format!("a/{}", target.strip_prefix("b/")?)
        };
        patch.push_str(&format!(
            "diff --git {source} {target}\n--- {source}\n+++ {target}\n"
        ));
    }
    for hunk in chosen {
        patch.push_str(&hunk.raw);
    }
    Some(patch)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TWO_HUNKS: &str = concat!(
        "diff --git a/src/limits.ts b/src/limits.ts\n",
        "index 1111111..2222222 100644\n",
        "--- a/src/limits.ts\n",
        "+++ b/src/limits.ts\n",
        "@@ -1,4 +1,4 @@ export const LIMITS = {\n",
        " a\n",
        "-  windowDays: 30,\n",
        "+  windowDays: 45,\n",
        " c\n",
        " d\n",
        "@@ -20,2 +20,3 @@ function refund(order) {\n",
        " x\n",
        "+y\n",
        " z\n",
        "\\ No newline at end of file\n",
    );

    #[test]
    fn hunks_carry_line_numbers_sections_and_counts() {
        let file = parse_file_patch("src/limits.ts", TWO_HUNKS);
        assert_eq!(file.hunks.len(), 2);
        let first = &file.hunks[0];
        assert_eq!(first.section, "export const LIMITS = {");
        assert_eq!((first.additions(), first.deletions()), (1, 1));
        assert!(first.complete);
        let numbers: Vec<_> = first.lines.iter().map(|l| (l.old, l.new)).collect();
        assert_eq!(
            numbers,
            [
                (Some(1), Some(1)),
                (Some(2), None),
                (None, Some(2)),
                (Some(3), Some(3)),
                (Some(4), Some(4)),
            ]
        );
        let second = &file.hunks[1];
        assert_eq!(second.lines[1].new, Some(21));
        assert!(second.raw.ends_with("\\ No newline at end of file\n"));
    }

    /// The display patch has lost its carriage returns and the patch read back from Git has
    /// not; both must name the same hunk.
    #[test]
    fn ids_ignore_line_endings_and_change_with_content_or_path() {
        let lf = parse_file_patch("src/limits.ts", TWO_HUNKS);
        let crlf = parse_file_patch("src/limits.ts", &TWO_HUNKS.replace('\n', "\r\n"));
        assert_eq!(lf.hunks[0].id, crlf.hunks[0].id);
        assert!(crlf.hunks[0].raw.contains("\r\n"));
        let edited = parse_file_patch("src/limits.ts", &TWO_HUNKS.replace("45", "60"));
        assert_ne!(lf.hunks[0].id, edited.hunks[0].id);
        assert_eq!(lf.hunks[1].id, edited.hunks[1].id);
        let moved = parse_file_patch("src/other.ts", TWO_HUNKS);
        assert_ne!(lf.hunks[0].id, moved.hunks[0].id);
    }

    /// Reverting the first hunk shifts the second one's `@@` numbers; its verdict must survive.
    #[test]
    fn ids_survive_line_shifts_and_repeats_are_numbered_apart() {
        let shifted = TWO_HUNKS.replace("@@ -20,2 +20,3 @@", "@@ -20,2 +19,3 @@");
        assert_eq!(
            parse_file_patch("src/limits.ts", TWO_HUNKS).hunks[1].id,
            parse_file_patch("src/limits.ts", &shifted).hunks[1].id
        );
        let twice =
            "diff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -1 +1 @@\n-a\n+b\n@@ -9 +9 @@\n-a\n+b\n";
        let file = parse_file_patch("f", twice);
        assert_eq!(file.hunks[1].id, format!("{}-2", file.hunks[0].id));
        let patch = revert_patch(&file, &[file.hunks[1].id.clone()]).unwrap();
        assert!(patch.ends_with("@@ -9 +9 @@\n-a\n+b\n") && !patch.contains("@@ -1 "));
    }

    #[test]
    fn a_truncated_hunk_is_incomplete_and_trailing_notes_are_not_lines() {
        let cut = "diff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -1,3 +1,3 @@\n a\n-b\n";
        let file = parse_file_patch("f", cut);
        assert!(!file.hunks[0].complete);
        assert_eq!(revert_patch(&file, &[file.hunks[0].id.clone()]), None);

        let noted =
            format!("{TWO_HUNKS}\n\n[Diff truncated; file and line counts remain complete.]\n");
        let file = parse_file_patch("src/limits.ts", &noted);
        assert!(file.hunks.iter().all(|hunk| hunk.complete));
        assert_eq!(file.hunks[1].lines.len(), 3);
    }

    #[test]
    fn a_redacted_placeholder_starts_no_hunk() {
        let file = parse_file_patch(
            ".env",
            "diff --git a/.env b/.env\n@@ sensitive file omitted @@\n",
        );
        assert!(file.hunks.is_empty());
    }

    #[test]
    fn split_rows_pair_removed_runs_with_the_added_runs_after_them() {
        let patch = concat!(
            "diff --git a/f b/f\n--- a/f\n+++ b/f\n",
            "@@ -1,4 +1,4 @@\n",
            " keep\n-one\n-two\n+uno\n+dos\n+tres\n-gone\n",
        );
        let hunk = &parse_file_patch("f", patch).hunks[0];
        let rows: Vec<_> = split_rows(&hunk.lines)
            .into_iter()
            .map(|(l, r)| (l.map(|l| l.text.as_str()), r.map(|r| r.text.as_str())))
            .collect();
        assert_eq!(
            rows,
            [
                (Some("keep"), Some("keep")),
                (Some("one"), Some("uno")),
                (Some("two"), Some("dos")),
                (None, Some("tres")),
                (Some("gone"), None),
            ]
        );
        assert_eq!(edit_pairs(&hunk.lines), [(1, 3), (2, 4)]);
    }

    #[test]
    fn changed_span_marks_only_the_edited_middle() {
        assert_eq!(
            changed_span("  windowDays: 30,", "  windowDays: 45,"),
            Some((14..16, 14..16))
        );
        assert_eq!(
            changed_span("if (a) return", "if (a && b) return"),
            Some((5..5, 5..10))
        );
        assert_eq!(changed_span("café 1", "café 2"), Some((6..7, 6..7)));
        assert_eq!(changed_span("abc", "xyz"), None);
        assert_eq!(changed_span("same", "same"), None);
    }

    #[test]
    fn revert_patch_keeps_only_chosen_hunks_under_a_plain_header() {
        let renamed = TWO_HUNKS
            .replace(
                "diff --git a/src/limits.ts b/src/limits.ts",
                "diff --git a/old.ts b/src/limits.ts",
            )
            .replace(
                "index 1111111..2222222 100644\n",
                "similarity index 90%\nrename from old.ts\nrename to src/limits.ts\n",
            )
            .replace("--- a/src/limits.ts", "--- a/old.ts");
        let file = parse_file_patch("src/limits.ts", &renamed);
        let patch = revert_patch(&file, &[file.hunks[1].id.clone()]).unwrap();
        assert!(patch.starts_with(
            "diff --git a/src/limits.ts b/src/limits.ts\n--- a/src/limits.ts\n+++ b/src/limits.ts\n@@ -20,2"
        ));
        assert!(!patch.contains("windowDays"));
        assert!(!patch.contains("rename"));
        assert_eq!(revert_patch(&file, &["missing".into()]), None);
        assert_eq!(revert_patch(&file, &[]), None);
    }

    #[test]
    fn revert_patch_quotes_the_old_side_like_the_new_one() {
        let patch = "diff --git \"a/caf\\303\\251\" \"b/caf\\303\\251\"\n--- \"a/caf\\303\\251\"\n+++ \"b/caf\\303\\251\"\n@@ -1 +1 @@\n-a\n+b\n";
        let file = parse_file_patch("café", patch);
        let out = revert_patch(&file, &[file.hunks[0].id.clone()]).unwrap();
        assert!(out.starts_with(
            "diff --git \"a/caf\\303\\251\" \"b/caf\\303\\251\"\n--- \"a/caf\\303\\251\"\n"
        ));
    }

    #[test]
    fn a_new_file_keeps_its_header_so_reverting_removes_it() {
        let patch = "diff --git a/n.txt b/n.txt\nnew file mode 100644\n--- /dev/null\n+++ b/n.txt\n@@ -0,0 +1,2 @@\n+a\n+b\n";
        let file = parse_file_patch("n.txt", patch);
        assert_eq!(
            revert_patch(&file, &[file.hunks[0].id.clone()]).unwrap(),
            patch
        );
    }
}
