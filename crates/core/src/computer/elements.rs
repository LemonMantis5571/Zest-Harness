//! Accessibility element table builder, 1:1 port of `freefall/src/freefall/elements.py`.
//!
//! Converts raw UI Automation nodes into a compact `#1..#150` table with
//! `@cx,cy` centers in the model's coordinate space (`pixels` or `norm1000`),
//! strictly dropping password fields and prioritizing enabled controls,
//! open menus/dialogs, disabled controls, and readable static text.

use serde::{Deserialize, Serialize};

use crate::computer::lines::CoordSpace;

/// Maximum elements included in a planner prompt (Freefall cap).
pub const MAX_ELEMENTS: usize = 150;

/// Raw accessibility node produced by the OS backend (UI Automation on Windows).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct AxNode {
    /// Stable runtime identifier bytes/ints used to re-find the element for `act_element`.
    pub runtime_id: Vec<i32>,
    /// Owner top-level window handle (`HWND` as `isize` on Windows).
    pub hwnd: isize,
    /// Owning process ID.
    pub pid: u32,
    /// Normalized role name (`button`, `edit`, `tab`, `listitem`, `menuitem`, `text`, ...).
    pub role: String,
    pub name: String,
    pub value: String,
    pub automation_id: String,
    /// Bounding rectangle `[x, y, w, h]` in frame pixels.
    pub rect_px: [f64; 4],
    pub enabled: bool,
    pub focused: bool,
    pub offscreen: bool,
    pub password: bool,
    /// Container hint when inside a topmost overlay (`in open menu`, `in open dialog`, etc.).
    pub overlay_tag: Option<String>,
}

/// Numbered `#N` element surfaced to the planner and referenced by `press #N`, `type #N`, `focus #N`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AxElement {
    pub id: usize,
    pub node: AxNode,
    /// Center `(cx, cy)` in frame pixels.
    pub center_px: (f64, f64),
}

/// Built table for one turn: numbered elements + formatted prompt lines.
#[derive(Clone, Debug, Default)]
pub struct ElementTable {
    pub elements: Vec<AxElement>,
    pub lines: Vec<String>,
    pub truncated: bool,
    pub password_detected: bool,
}

impl ElementTable {
    pub fn get(&self, id: usize) -> Option<&AxElement> {
        id.checked_sub(1).and_then(|idx| self.elements.get(idx))
    }
}

fn is_interactive_role(role: &str) -> bool {
    matches!(
        role,
        "button"
            | "edit"
            | "text_field"
            | "combobox"
            | "checkbox"
            | "radiobutton"
            | "hyperlink"
            | "link"
            | "listitem"
            | "treeitem"
            | "menuitem"
            | "tabitem"
            | "slider"
            | "splitbutton"
            | "spinner"
            | "dataitem"
            | "document"
    )
}

fn is_text_or_image_role(role: &str) -> bool {
    matches!(role, "text" | "image" | "headeritem" | "statusbar")
}

fn clean_inline(text: &str, max_chars: usize) -> String {
    let collapsed: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let count = collapsed.chars().count();
    if count <= max_chars {
        collapsed
    } else {
        let mut s: String = collapsed
            .chars()
            .take(max_chars.saturating_sub(1))
            .collect();
        s.push('…');
        s
    }
}

/// Build Freefall's prioritized `#1..#150` element table from raw [`AxNode`]s.
pub fn build_element_table(
    nodes: &[AxNode],
    frame_w: u32,
    frame_h: u32,
    space: CoordSpace,
) -> ElementTable {
    let mut password_detected = false;
    let mut overlay_controls: Vec<&AxNode> = Vec::new();
    let mut enabled_controls: Vec<&AxNode> = Vec::new();
    let mut disabled_controls: Vec<&AxNode> = Vec::new();
    let mut readable_text: Vec<&AxNode> = Vec::new();

    let fw = frame_w.max(1) as f64;
    let fh = frame_h.max(1) as f64;

    for node in nodes {
        if node.password {
            password_detected = true;
            continue;
        }
        if node.offscreen {
            continue;
        }
        let [x, y, w, h] = node.rect_px;
        if w < 2.0 || h < 2.0 {
            continue;
        }
        let cx = x + w * 0.5;
        let cy = y + h * 0.5;
        if cx < 0.0 || cy < 0.0 || cx > fw || cy > fh {
            continue;
        }
        let role = node.role.as_str();
        let has_label = !node.name.trim().is_empty() || !node.value.trim().is_empty();
        if is_interactive_role(role) {
            if !has_label && role != "edit" && role != "document" {
                continue;
            }
            if node.overlay_tag.is_some() && node.enabled {
                overlay_controls.push(node);
            } else if node.enabled {
                enabled_controls.push(node);
            } else {
                disabled_controls.push(node);
            }
        } else if has_label && (is_text_or_image_role(role) || role == "group") {
            readable_text.push(node);
        }
    }

    // Reading order (top-to-bottom in 16px rows, then left-to-right).
    let reading_order = |a: &&AxNode, b: &&AxNode| {
        let ay = (a.rect_px[1] / 16.0).floor() as i32;
        let by = (b.rect_px[1] / 16.0).floor() as i32;
        ay.cmp(&by)
            .then_with(|| a.rect_px[0].total_cmp(&b.rect_px[0]))
    };
    overlay_controls.sort_by(reading_order);
    enabled_controls.sort_by(reading_order);
    disabled_controls.sort_by(reading_order);
    readable_text.sort_by(reading_order);

    let total_candidates = overlay_controls.len()
        + enabled_controls.len()
        + disabled_controls.len()
        + readable_text.len();

    let mut elements = Vec::with_capacity(total_candidates.min(MAX_ELEMENTS));
    let mut lines = Vec::with_capacity(total_candidates.min(MAX_ELEMENTS));

    let ordered = overlay_controls
        .into_iter()
        .chain(enabled_controls)
        .chain(disabled_controls)
        .chain(readable_text);

    for node in ordered {
        if elements.len() >= MAX_ELEMENTS {
            break;
        }
        let id = elements.len() + 1;
        let cx = node.rect_px[0] + node.rect_px[2] * 0.5;
        let cy = node.rect_px[1] + node.rect_px[3] * 0.5;
        let el = AxElement {
            id,
            node: node.clone(),
            center_px: (cx, cy),
        };
        lines.push(format_element_line(&el, frame_w, frame_h, space));
        elements.push(el);
    }

    ElementTable {
        truncated: total_candidates > elements.len(),
        elements,
        lines,
        password_detected,
    }
}

/// Format one element line matching Freefall's compact syntax:
/// `#1 button "Send" @512,940`
pub fn format_element_line(
    el: &AxElement,
    frame_w: u32,
    frame_h: u32,
    space: CoordSpace,
) -> String {
    let (mx, my) = space.from_frame_px(el.center_px.0, el.center_px.1, frame_w, frame_h);
    let mut out = format!("#{} {}", el.id, el.node.role);
    let name = clean_inline(&el.node.name, 72);
    if !name.is_empty() {
        out.push_str(&format!(" \"{}\"", name.replace('"', "'")));
    }
    let val = clean_inline(&el.node.value, 60);
    if !val.is_empty() && val != name {
        out.push_str(&format!(" = \"{}\"", val.replace('"', "'")));
    }
    if let Some(tag) = &el.node.overlay_tag {
        out.push_str(&format!(" ({tag})"));
    }
    if !el.node.enabled {
        out.push_str(" [disabled]");
    }
    if el.node.focused {
        out.push_str(" [focused]");
    }
    out.push_str(&format!(" @{mx},{my}"));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(role: &str, name: &str, x: f64, y: f64) -> AxNode {
        AxNode {
            role: role.into(),
            name: name.into(),
            rect_px: [x, y, 80.0, 24.0],
            enabled: true,
            ..Default::default()
        }
    }

    #[test]
    fn password_fields_are_dropped_and_flagged() {
        let mut pw = node("edit", "Password", 10.0, 10.0);
        pw.password = true;
        let ok = node("button", "Sign in", 10.0, 50.0);
        let table = build_element_table(&[pw, ok], 1000, 1000, CoordSpace::Norm1000);
        assert!(table.password_detected);
        assert_eq!(table.elements.len(), 1);
        assert_eq!(table.elements[0].node.name, "Sign in");
        assert!(table.lines[0].contains("#1 button \"Sign in\" @50,62"));
    }

    #[test]
    fn overlays_sort_before_regular_enabled_and_text() {
        let text = node("text", "Header", 10.0, 5.0);
        let btn = node("button", "Save", 10.0, 20.0);
        let mut menu = node("menuitem", "Move to AFK", 10.0, 100.0);
        menu.overlay_tag = Some("in open menu".into());
        let table = build_element_table(&[text, btn, menu], 1000, 1000, CoordSpace::Pixels);
        assert_eq!(table.elements[0].node.name, "Move to AFK");
        assert_eq!(table.elements[1].node.name, "Save");
        assert_eq!(table.elements[2].node.name, "Header");
    }
}
