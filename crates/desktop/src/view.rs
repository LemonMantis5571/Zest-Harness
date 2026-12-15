//! Selectable text element, cross-block selection state and the Markdown -> element renderer.

use crate::md::{Block, Doc, SpanKind, Unit};
use gpui::prelude::*;
use gpui::*;
use std::cell::RefCell;
use std::collections::HashMap;
use std::ops::Range;
use std::rc::Rc;

// Short names for the theme tokens the views use most.
pub use crate::theme::{MONO, border, link, sans};
pub fn bg() -> u32 { crate::theme::canvas() }
pub fn fg() -> u32 { crate::theme::foreground() }
pub fn muted() -> u32 { crate::theme::muted_foreground() }
pub fn panel() -> u32 { crate::theme::card() }
pub fn sel_bg() -> u32 { crate::theme::selection() }

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Pos {
    pub msg: usize,
    pub unit: usize,
    pub off: usize,
}

pub struct Hit {
    pub layout: TextLayout,
    pub bounds: Bounds<Pixels>,
}

#[derive(Default)]
pub struct Shared {
    pub anchor: Option<Pos>,
    pub focus: Option<Pos>,
    pub dragging: bool,
    pub down_at: Option<Point<Pixels>>,
    /// Units painted this frame. Off-screen units are absent (the list is virtualized), so
    /// hit-testing uses this and copy uses the document model.
    pub hits: HashMap<(usize, usize), Hit>,
    /// Painted bounds of trace rows, by message index. `ListState::bounds_for_item` returns `None`
    /// for every item while the list follows the tail, so anything that must know where a row is
    /// at the tail has to record it at paint time.
    pub rows: HashMap<usize, Bounds<Pixels>>,
    /// Recently copied code block key + timestamp for brief green checkmark feedback.
    pub copied_code: Option<(usize, std::time::Instant)>,
}

pub type SharedRef = Rc<RefCell<Shared>>;

impl Shared {
    pub fn ordered(&self) -> Option<(Pos, Pos)> {
        let (a, b) = (self.anchor?, self.focus?);
        Some(if a <= b { (a, b) } else { (b, a) })
    }

    pub fn range_for(&self, msg: usize, unit: usize, len: usize) -> Option<Range<usize>> {
        let (a, b) = self.ordered()?;
        let k = (msg, unit);
        if k < (a.msg, a.unit) || k > (b.msg, b.unit) {
            return None;
        }
        let s = if k == (a.msg, a.unit) { a.off } else { 0 };
        let e = if k == (b.msg, b.unit) { b.off } else { len };
        (s < e).then_some(s..e.min(len))
    }

    fn pos_in(hit: &Hit, key: (usize, usize), p: Point<Pixels>) -> Pos {
        let off = if p.y > hit.bounds.bottom() {
            hit.layout.len()
        } else {
            match hit.layout.index_for_position(p) {
                Ok(i) | Err(i) => i,
            }
        };
        Pos { msg: key.0, unit: key.1, off }
    }

    /// Nearest painted unit to `p`, with the byte offset under it. Used while dragging.
    pub fn pos_at(&self, p: Point<Pixels>) -> Option<Pos> {
        let mut best: Option<(f32, (usize, usize), &Hit)> = None;
        for (k, h) in &self.hits {
            let dy = (h.bounds.top() - p.y).max(p.y - h.bounds.bottom()).max(px(0.));
            let dx = (h.bounds.left() - p.x).max(p.x - h.bounds.right()).max(px(0.));
            let d = dy.as_f32() * 4. + dx.as_f32();
            if best.as_ref().is_none_or(|b| d < b.0) {
                best = Some((d, *k, h));
            }
        }
        best.map(|(_, k, h)| Self::pos_in(h, k, p))
    }

    /// Only when the pointer is actually over text (link clicks).
    pub fn exact_pos_at(&self, p: Point<Pixels>) -> Option<Pos> {
        self.hits.iter().find_map(|(k, h)| {
            if !h.bounds.contains(&p) {
                return None;
            }
            h.layout.index_for_position(p).ok().map(|off| Pos { msg: k.0, unit: k.1, off })
        })
    }
}

/// Wraps `StyledText` so each paint records the layout for hit-testing.
pub struct SelText {
    pub inner: StyledText,
    pub key: (usize, usize),
    pub shared: SharedRef,
}

impl IntoElement for SelText {
    type Element = Self;
    fn into_element(self) -> Self {
        self
    }
}

impl Element for SelText {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }
    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }
    fn request_layout(
        &mut self,
        id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        self.inner.request_layout(id, inspector_id, window, cx)
    }
    fn prepaint(
        &mut self,
        id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        state: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        self.inner.prepaint(id, inspector_id, bounds, state, window, cx)
    }
    fn paint(
        &mut self,
        id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        rl: &mut (),
        pp: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        self.inner.paint(id, inspector_id, bounds, rl, pp, window, cx);
        self.shared
            .borrow_mut()
            .hits
            .insert(self.key, Hit { layout: self.inner.layout().clone(), bounds });
    }
}

fn styled(unit: &Unit, sel: Option<Range<usize>>) -> StyledText {
    let len = unit.text.len();
    let mut cuts = vec![0, len];
    for (r, _) in &unit.spans {
        cuts.push(r.start.min(len));
        cuts.push(r.end.min(len));
    }
    if let Some(s) = &sel {
        cuts.push(s.start);
        cuts.push(s.end);
    }
    cuts.sort_unstable();
    cuts.dedup();
    let mut highlights = vec![];
    let mut mono_ranges = vec![];
    for w in cuts.windows(2) {
        let (a, b) = (w[0], w[1]);
        if a >= b {
            continue;
        }
        let mut hs = HighlightStyle::default();
        let mut touched = false;
        let mut mono = false;
        for (r, k) in &unit.spans {
            if r.start <= a && r.end >= b {
                touched = true;
                match k {
                    SpanKind::Bold => hs.font_weight = Some(FontWeight::SEMIBOLD),
                    SpanKind::Italic => hs.font_style = Some(FontStyle::Italic),
                    SpanKind::Strike => {
                        hs.strikethrough = Some(StrikethroughStyle { thickness: px(1.), color: None })
                    }
                    SpanKind::Code => {
                        hs.background_color = Some(rgb(crate::theme::secondary()).into());
                        hs.color = Some(rgb(crate::theme::foreground()).into());
                        mono = true;
                    }
                    SpanKind::Link(_) => {
                        hs.color = Some(rgb(link()).into());
                    }
                    SpanKind::Color(c) => hs.color = Some(*c),
                }
            }
        }
        if let Some(s) = &sel {
            if s.start <= a && s.end >= b {
                hs.background_color = Some(rgb(sel_bg()).into());
                touched = true;
            }
        }
        if touched {
            highlights.push((a..b, hs));
        }
        if mono && !unit.mono {
            mono_ranges.push((a..b, SharedString::from(MONO)));
        }
    }
    let mut st = StyledText::new(unit.text.clone()).with_highlights(highlights);
    if !mono_ranges.is_empty() {
        st = st.with_font_family_overrides(mono_ranges);
    }
    st
}

fn unit_el(doc: &Doc, unit: usize, msg: usize, shared: &SharedRef) -> SelText {
    let u = &doc.units[unit];
    let sel = shared.borrow().range_for(msg, unit, u.text.len());
    SelText { inner: styled(u, sel), key: (msg, unit), shared: shared.clone() }
}

fn quoted(el: Div, quote: usize) -> Div {
    if quote > 0 {
        el.border_l_2().border_color(rgb(border())).pl_3().text_color(rgb(muted()))
    } else {
        el
    }
}

/// Left edge of a list item's text: its nesting indent, the 20 px marker column and the 8 px gap.
fn list_text_offset(indent: usize) -> f32 {
    18. * indent.saturating_sub(1) as f32 + 28.
}

pub fn render_blocks(doc: &Rc<Doc>, msg: usize, shared: &SharedRef) -> Vec<AnyElement> {
    let mut out = vec![];
    let mut previous_item = false;
    for block in &doc.blocks {
        // Markdown spacing: 4 px between list items, 12 px elsewhere.
        let item = matches!(block, Block::Item { .. });
        let gap = if out.is_empty() { 0. } else if item && previous_item { 4. } else { 12. };
        previous_item = item;
        let el: AnyElement = match block {
            Block::Heading { level, unit } => {
                let size = match level {
                    1 => 16.,
                    2 => 15.,
                    _ => 14.,
                };
                div()
                    .mt_2()
                    .text_size(px(size))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(unit_el(doc, *unit, msg, shared))
                    .into_any_element()
            }
            Block::Para { unit, quote } => {
                quoted(div(), *quote).child(unit_el(doc, *unit, msg, shared)).into_any_element()
            }
            Block::Item { unit, depth, marker, quote } => quoted(div(), *quote)
                .flex()
                .flex_row()
                .gap_2()
                .pl(px(18. * *depth as f32))
                .child(div().w(px(20.)).flex_shrink_0().text_color(rgb(muted())).child(marker.clone()))
                .child(div().flex_1().min_w_0().child(unit_el(doc, *unit, msg, shared)))
                .into_any_element(),
            Block::Code { lang, unit, indent } => {
                let text = doc.units[*unit].text.to_string();
                div()
                    .when(*indent > 0, |d| d.ml(px(list_text_offset(*indent))))
                    .my_1()
                    .rounded(px(8.))
                    .bg(rgb(panel()))
                    .border_1()
                    .border_color(rgb(border()))
                    .overflow_hidden()
                    .child(
                        div()
                            .min_h(px(36.))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .px_3()
                            .border_b_1()
                            .border_color(rgb(border()))
                            .child(
                                div()
                                    .px(px(6.))
                                    .py(px(2.))
                                    .rounded(px(6.))
                                    .border_1()
                                    .border_color(rgb(border()))
                                    .bg(rgb(crate::theme::chip_bg()))
                                    .font_family(MONO)
                                    .text_size(px(11.))
                                    .line_height(px(12.))
                                    .text_color(rgb(muted()))
                                    .child(if lang.is_empty() { "TEXT".to_string() } else { lang.to_uppercase() }),
                            )
                            .child(div().flex_1())
                            .child({
                                let code_key = msg * 10_000 + *unit;
                                let copied = shared.borrow().copied_code.is_some_and(|(k, at)| {
                                    k == code_key && at.elapsed() < std::time::Duration::from_millis(1500)
                                });
                                let shared_click = shared.clone();
                                crate::ui::icon_button(
                                    ("copy-code", code_key),
                                    if copied { crate::theme::Icon::Check } else { crate::theme::Icon::Copy },
                                    if copied { "Copied" } else { "Copy code" },
                                    move |_, window, cx| {
                                        cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
                                        shared_click.borrow_mut().copied_code =
                                            Some((code_key, std::time::Instant::now()));
                                        window.refresh();
                                        let handle = window.window_handle();
                                        let shared_clear = shared_click.clone();
                                        cx.spawn(async move |cx| {
                                            cx.background_executor()
                                                .timer(std::time::Duration::from_millis(1500))
                                                .await;
                                            let _ = cx.update(|cx| {
                                                let should_clear = shared_clear
                                                    .borrow()
                                                    .copied_code
                                                    .is_some_and(|(k, at)| {
                                                        k == code_key
                                                            && at.elapsed()
                                                                >= std::time::Duration::from_millis(1450)
                                                    });
                                                if should_clear {
                                                    shared_clear.borrow_mut().copied_code = None;
                                                    let _ = handle.update(cx, |_, w, _| w.refresh());
                                                }
                                            });
                                        })
                                        .detach();
                                    },
                                )
                                .when(copied, |d| d.text_color(rgb(crate::theme::primary())))
                            }),
                    )
                    .child(
                        div()
                            .id(("code-scroll", msg * 10_000 + *unit))
                            .overflow_x_scroll()
                            .p_3()
                            .font_family(MONO)
                            .text_size(px(13.))
                            .line_height(px(24.))
                            .child(div().flex_none().whitespace_nowrap().child(unit_el(doc, *unit, msg, shared))),
                    )
                    .into_any_element()
            }
            Block::Table { rows, indent } => div()
                .when(*indent > 0, |d| d.ml(px(list_text_offset(*indent))))
                .flex()
                .flex_col()
                .rounded(px(12.))
                .border_1()
                .border_color(rgb(crate::theme::soft_border()))
                .bg(rgb(crate::theme::table_bg()))
                .overflow_hidden()
                .text_size(px(13.))
                .children(rows.iter().enumerate().map(|(ri, cells)| {
                    div()
                        .flex()
                        .flex_row()
                        .when(ri == 0, |d| {
                            d.bg(rgb(crate::theme::table_head()))
                                .text_size(px(11.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(muted()))
                                .border_b_1()
                                .border_color(rgb(border()))
                        })
                        .when(ri > 1, |d| d.border_t_1().border_color(rgb(crate::theme::canvas_line())))
                        .children(cells.iter().enumerate().map(|(ci, u)| {
                            div()
                                .flex_1()
                                .min_w_0()
                                .px_3()
                                .py(px(if ri == 0 { 8. } else { 10. }))
                                .when(ri > 0 && ci > 0, |d| d.text_color(rgb(muted())))
                                .child(unit_el(doc, *u, msg, shared))
                        }))
                }))
                .into_any_element(),
            Block::Rule => div().h(px(1.)).my_4().bg(rgb(border())).into_any_element(),
            Block::Image { src, alt, indent } => image_el(src, alt, msg, out.len())
                .map(|el| div().pl(px(if *indent > 0 { list_text_offset(*indent) } else { 0. })).child(el).into_any_element())
                .unwrap_or_else(|| div().text_color(rgb(muted())).child(format!("[image: {alt}]")).into_any_element()),
        };
        out.push(div().mt(px(gap)).child(el).into_any_element());
    }
    out
}

/// Where a Markdown image comes from, after deciding whether to show it.
#[derive(Clone, Debug, PartialEq)]
pub enum ImageSrc {
    /// A local raster file (an absolute path or a `file://` URL).
    Local(std::path::PathBuf),
    /// A raster `data:` URL, decoded.
    Data(std::sync::Arc<Image>),
    /// An http(s) image. The transcript never fetches it; it shows a link to open it instead.
    Remote(String),
}

fn raster_format(ext: &str) -> Option<ImageFormat> {
    Some(match ext.to_ascii_lowercase().as_str() {
        "png" => ImageFormat::Png,
        "jpg" | "jpeg" => ImageFormat::Jpeg,
        "gif" => ImageFormat::Gif,
        "webp" => ImageFormat::Webp,
        "bmp" => ImageFormat::Bmp,
        _ => return None,
    })
}

thread_local! {
    /// Decoded `data:` images by URL, so a message is not decoded again on every frame.
    static DATA_IMAGES: RefCell<HashMap<String, Option<std::sync::Arc<Image>>>> = RefCell::new(HashMap::new());
}

/// Decides how to show an image: local raster files and raster `data:` URLs inline, http(s)
/// as a link, anything else (relative paths, other schemes, SVG) not at all.
pub fn image_source(src: &str) -> Option<ImageSrc> {
    use base64::Engine as _;
    let src = src.trim();
    if let Some(rest) = src.strip_prefix("data:image/") {
        let (meta, payload) = rest.split_once(',')?;
        let (ext, encoding) = meta.split_once(';').unwrap_or((meta, ""));
        let format = raster_format(ext)?;
        if encoding != "base64" {
            return None;
        }
        return DATA_IMAGES.with(|cache| {
            cache
                .borrow_mut()
                .entry(src.to_string())
                .or_insert_with(|| {
                    base64::engine::general_purpose::STANDARD
                        .decode(payload.trim())
                        .ok()
                        .map(|bytes| std::sync::Arc::new(Image::from_bytes(format, bytes)))
                })
                .clone()
                .map(ImageSrc::Data)
        });
    }
    if src.starts_with("http://") || src.starts_with("https://") {
        return Some(ImageSrc::Remote(src.to_string()));
    }
    let path = match url::Url::parse(src) {
        Ok(url) if url.scheme() == "file" => url.to_file_path().ok()?,
        _ => std::path::PathBuf::from(src),
    };
    let raster = path.extension().and_then(|e| e.to_str()).and_then(raster_format).is_some();
    (path.is_absolute() && raster).then_some(ImageSrc::Local(path))
}

fn image_el(src: &str, alt: &str, msg: usize, index: usize) -> Option<AnyElement> {
    let id = SharedString::from(format!("image-{msg}-{index}"));
    let label = if alt.trim().is_empty() { "Image".to_string() } else { alt.trim().to_string() };
    let shown = |source: ImageSource| {
        div()
            .id(id.clone())
            .role(accesskit::Role::Image)
            .aria_label(SharedString::from(label.clone()))
            .max_w(px(560.))
            .child(img(source).max_w_full().max_h(px(420.)).object_fit(ObjectFit::Contain).rounded(px(8.)))
            .into_any_element()
    };
    Some(match image_source(src)? {
        ImageSrc::Local(path) => shown(path.into()),
        ImageSrc::Data(image) => shown(ImageSource::Image(image)),
        ImageSrc::Remote(url) => {
            let host = url::Url::parse(&url).ok().and_then(|u| u.host_str().map(str::to_string)).unwrap_or_default();
            div()
                .id(id)
                .role(accesskit::Role::Link)
                .aria_label(SharedString::from(format!("Open image {label} from {host}")))
                .cursor_pointer()
                .text_color(rgb(crate::theme::link()))
                .child(format!("View image: {label} ({host})"))
                .on_click(move |_, _, cx| cx.open_url(&url))
                .into_any_element()
        }
    })
}

pub fn render_user(doc: &Rc<Doc>, msg: usize, shared: &SharedRef, attachments: usize) -> AnyElement {
    div()
        .w_full()
        .flex()
        .flex_col()
        .items_end()
        .gap(px(6.))
        .child(
            div()
                .max_w(relative(0.85))
                .rounded(px(12.))
                .bg(rgb(crate::theme::user_bubble()))
                .px_3()
                .py_2()
                .text_size(px(13.5))
                .line_height(px(22.))
                .child(unit_el(doc, 0, msg, shared)),
        )
        .when(attachments > 0, |d| {
            d.child(div().text_size(px(12.)).text_color(rgb(muted())).child(format!("{attachments} image attachment(s)")))
        })
        .into_any_element()
}

pub fn render_assistant(doc: &Rc<Doc>, msg: usize, shared: &SharedRef, live: bool) -> AnyElement {
    div()
        .w_full()
        .child(
            div()
                .flex()
                .flex_col()
                .text_size(px(15.))
                .line_height(px(25.))
                .children(render_blocks(doc, msg, shared))
                .when(live, |d| {
                    d.child(
                        div()
                            .mt(px(4.))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.))
                            .child(crate::theme::zest_pulse(("stream-zest-pulse", msg), 12.))
                            .child(
                                div()
                                    .w(px(6.))
                                    .h(px(16.))
                                    .rounded(px(1.))
                                    .bg(crate::theme::alpha(fg(), 0.7))
                                    .with_animation(
                                        ("stream-cursor", msg),
                                        Animation::new(std::time::Duration::from_millis(950))
                                            .repeat_synced()
                                            .with_easing(pulsating_between(0.18, 0.85)),
                                        |el, alpha| el.bg(crate::theme::alpha(fg(), alpha)),
                                    ),
                            ),
                    )
                }),
        )
        .into_any_element()
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ToolStatus {
    Running,
    Ok,
    Error,
}

#[derive(Clone, Debug)]
pub enum TraceKind {
    Recorded { label: String, status: String },
    Thinking { live: bool, secs: f32 },
    Tool { name: String, status: ToolStatus, secs: f32 },
    /// The `steps` rows right after this one, folded away; `secs` from their saved times.
    Fold { steps: usize, secs: Option<f32>, failed: usize },
}

/// One collapsible row of an agent turn (reasoning or a tool call). Its body is an ordinary `Doc`, so
/// selection, copy and highlighting work in it with no extra code.
#[derive(Clone, Debug)]
pub struct Trace {
    pub kind: TraceKind,
    /// One-line description shown in the header (first line of the tool result).
    pub title: String,
    pub open: bool,
    /// Set once the user clicks the row so auto-folding a finished thinking block respects their choice.
    pub user_toggled: bool,
}

pub fn render_trace(
    msg: usize,
    tr: &Trace,
    doc: &Rc<Doc>,
    shared: &SharedRef,
    root: Option<&std::path::Path>,
    on_toggle: Rc<dyn Fn(&mut Window, &mut App)>,
) -> AnyElement {
    use crate::theme::{self, Icon};
    // One quiet line per step: an icon, what happened in plain words, and the
    // command or path it touched. Failure tints the icon instead of adding words.
    let (step, badge, running, failed) = match &tr.kind {
        TraceKind::Recorded { label, status } => {
            let running = status == "running";
            (
                describe_step(label, &tr.title, running, root),
                String::new(),
                running,
                matches!(status.as_str(), "error" | "failed"),
            )
        }
        TraceKind::Thinking { live, secs } => (
            Step {
                icon: Icon::Brain,
                text: if *live { "Thinking" } else { "Thought" }.to_string(),
                detail: None,
                mono: false,
            },
            if *live { String::new() } else { format!("{:.0}s", secs.max(1.0)) },
            *live,
            false,
        ),
        TraceKind::Fold { steps, secs, failed } => (
            Step { icon: Icon::ListChecks, text: fold_label(*steps, *secs, *failed), detail: None, mono: false },
            String::new(),
            false,
            *failed > 0,
        ),
        TraceKind::Tool { name, status, secs, .. } => {
            let running = *status == ToolStatus::Running;
            (
                describe_step(name, &tr.title, running, root),
                if running { String::new() } else { format!("{secs:.1}s") },
                running,
                *status == ToolStatus::Error,
            )
        }
    };
    let is_thinking = matches!(tr.kind, TraceKind::Thinking { .. });
    // A fold has no body of its own: its steps are the rows after it.
    let has_body = !doc.units.is_empty() || matches!(tr.kind, TraceKind::Fold { .. });
    let sh = shared.clone();
    let group = SharedString::from(format!("trace-{msg}"));
    let aria = match &step.detail {
        Some(detail) => format!("{} {detail}", step.text),
        None => step.text.clone(),
    } + if failed && !matches!(tr.kind, TraceKind::Fold { .. }) { ", failed" } else { "" };
    let text_el = {
        let base = div().when(step.mono, |d| d.font_family(MONO).text_size(px(13.)));
        if running {
            base.flex_none().child(theme::shimmer_text(("trace-shimmer", msg), step.text.clone(), muted(), fg(), 2000))
                .into_any_element()
        } else if step.detail.is_none() {
            // A row that is only its text (a command) truncates it instead of the detail.
            base.min_w_0().truncate().child(step.text.clone()).into_any_element()
        } else {
            base.flex_none().child(step.text.clone()).into_any_element()
        }
    };
    let icon_color = if failed { theme::destructive() } else { muted() };
    let chevron = theme::icon(Icon::ChevronRight, 14.)
        .with_transformation(Transformation::rotate(radians(if tr.open {
            std::f32::consts::FRAC_PI_2
        } else {
            0.0
        })))
        .group_hover(group.clone(), |s| s.text_color(rgb(fg())));
    div()
        .w_full()
        .relative()
        .child(
            canvas(
                |_, _, _| (),
                move |bounds, _, _, _| {
                    sh.borrow_mut().rows.insert(msg, bounds);
                },
            )
            .absolute()
            .top_0()
            .left_0()
            .size_full(),
        )
        .child(
            div()
                .id(("trace", msg))
                .group(group.clone())
                .role(Role::Button).aria_label(aria).aria_expanded(tr.open).tab_index(0)
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .cursor_pointer()
                .text_size(px(14.))
                .text_color(rgb(muted()))
                .hover(|s| s.text_color(rgb(fg())))
                .child(
                    div()
                        .flex_none()
                        .w(px(18.))
                        .flex()
                        .justify_center()
                        .child(
                            theme::icon(step.icon, 15.)
                                .text_color(if failed {
                                    theme::alpha(icon_color, 0.75)
                                } else {
                                    theme::alpha(icon_color, 0.8)
                                })
                                .group_hover(group, |s| s.text_color(rgb(fg()))),
                        ),
                )
                .child(text_el)
                .when_some(step.detail.clone(), |d, detail| {
                    d.child(
                        div()
                            .min_w_0()
                            .truncate()
                            .font_family(MONO)
                            .text_size(px(12.5))
                            .text_color(theme::alpha(muted(), 0.8))
                            .child(detail),
                    )
                })
                .child(div().flex_1())
                .child(
                    div()
                        .flex_none()
                        .text_size(px(12.))
                        .text_color(theme::alpha(muted(), 0.7))
                        .child(badge),
                )
                .when(has_body, |d| d.child(chevron))
                // Screen readers (and gpui-control) open and close a row through
                // Expand / Collapse rather than a click.
                .on_a11y_action(accesskit::Action::Expand, {
                    let toggle = on_toggle.clone();
                    let open = tr.open;
                    move |_, window, cx| if !open { toggle(window, cx) }
                })
                .on_a11y_action(accesskit::Action::Collapse, {
                    let toggle = on_toggle.clone();
                    let open = tr.open;
                    move |_, window, cx| if open { toggle(window, cx) }
                })
                .on_click(move |_, window, cx| on_toggle(window, cx)),
        )
        .when(tr.open && has_body, |d| {
            let body = div()
                .id(("trace-body", msg))
                .ml(px(7.))
                .mt_2()
                .mb_1()
                .pl_4()
                .pr_1()
                .border_l_1()
                .border_color(rgb(border()))
                .flex()
                .flex_col()
                .text_size(px(13.))
                .text_color(rgb(muted()))
                .line_height(px(21.))
                .when(is_thinking, |b| b.max_h(px(240.)).overflow_y_scroll())
                .children(render_blocks(doc, msg, shared));
            d.child(body)
        })
        .into_any_element()
}

/// What one step row says: an icon and plain words for what happened, with the
/// command or path it touched. Modelled on t3code's work log and Detent's
/// agent chat: Codex's `$ "C:\\...\\powershell.exe" -Command 'cargo test'`
/// reads `cargo test`, and `Editing C:\\project\\src\\lib.rs` reads
/// `Edited src/lib.rs`.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Step {
    pub icon: crate::theme::Icon,
    pub text: String,
    pub detail: Option<String>,
    /// The text is itself a command, so it is set in the code face.
    pub mono: bool,
}

pub(crate) fn describe_step(name: &str, title: &str, running: bool, root: Option<&std::path::Path>) -> Step {
    use crate::theme::Icon;
    let tense = |now: &str, past: &str| if running { now } else { past }.to_string();
    let step = |icon, text: String, detail: Option<String>| Step {
        icon,
        text,
        detail: detail.filter(|d| !d.is_empty()),
        mono: false,
    };
    let command = |line: &str| {
        let line = line.strip_prefix("$ ").unwrap_or(line);
        Step {
            icon: Icon::Terminal,
            text: zest_core::tools::bash::display_command(line),
            detail: None,
            mono: true,
        }
    };
    let title = title.trim();
    let lower = name.to_ascii_lowercase();
    if lower == "provider" {
        // Provider-owned activity (Codex, Cursor, the secret guard): the title
        // is all there is, written by `describe_started_item` and friends.
        if title.starts_with("$ ") {
            return command(title);
        }
        if let Some(path) = title.strip_prefix("Editing ") {
            return match path {
                "files" => step(Icon::SquarePen, tense("Editing files", "Edited files"), None),
                path => step(Icon::SquarePen, tense("Editing", "Edited"), Some(relative_to(path, root))),
            };
        }
        if let Some(tool) = title.strip_prefix("MCP ") {
            return step(Icon::Plug, tool.to_string(), None);
        }
        if let Some(rest) = title.strip_prefix("Searching web") {
            let query = rest.trim_start_matches(':').trim();
            return step(Icon::Globe, tense("Searching the web", "Searched the web"), Some(query.to_string()));
        }
        if let Some(rest) = title.strip_prefix("Kept:") {
            return step(Icon::ShieldCheck, "Kept".into(), Some(rest.trim().to_string()));
        }
        if title.starts_with("Undone:") || title.starts_with("Could not undo") {
            return step(Icon::Shield, title.to_string(), None);
        }
        return step(Icon::Activity, title.to_string(), None);
    }
    let detail = (!title.is_empty()).then(|| relative_to(title, root));
    match lower.as_str() {
        "bash" | "shell" | "run_command" | "command" | "codex_command" => {
            if title.is_empty() {
                step(Icon::Terminal, tense("Running command", "Ran command"), None)
            } else {
                command(title)
            }
        }
        "read_file" | "read" => step(Icon::Eye, tense("Reading", "Read"), detail),
        "edit_file" | "edit" | "multi_edit" | "apply_patch" => step(Icon::SquarePen, tense("Editing", "Edited"), detail),
        "write_file" | "write" => step(Icon::SquarePen, tense("Writing", "Wrote"), detail),
        "codex_file_change" | "file_change" => step(Icon::SquarePen, "File change".into(), detail),
        "glob" | "grep" | "search" | "list_dir" | "ls" => step(Icon::Search, tense("Searching", "Searched"), detail),
        "web_search" => step(Icon::Globe, tense("Searching the web", "Searched the web"), detail),
        "web_fetch" => step(Icon::Globe, tense("Fetching", "Fetched"), detail),
        "delegate_external" | "delegate" => step(Icon::Bot, tense("Delegating", "Delegated"), detail),
        "ask_user" | "question" => step(Icon::MessageSquare, "Asked".into(), detail),
        "thought" | "thinking" => step(Icon::Brain, "Thought".into(), detail),
        _ => step(trace_icon(name), humanize_tool(name), detail),
    }
}

/// `mcp__github__create_issue` reads "Create issue", `browser_click` "Browser click".
fn humanize_tool(name: &str) -> String {
    let base = name.rsplit("__").next().unwrap_or(name).replace(['_', '-'], " ");
    let mut chars = base.trim().chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => name.to_string(),
    }
}

/// `text` with the project's own path removed, so `D:\\work\\app\\src\\lib.rs`
/// reads `src/lib.rs`. Paths outside the project stay as they are.
pub(crate) fn relative_to(text: &str, root: Option<&std::path::Path>) -> String {
    let Some(root) = root.map(|r| r.to_string_lossy().replace('\\', "/")) else {
        return text.to_string();
    };
    // `canonicalize` gives `\\?\C:\...` on Windows; the text never carries that prefix.
    let root = root.strip_prefix("//?/").unwrap_or(&root).trim_end_matches('/');
    if root.is_empty() {
        return text.to_string();
    }
    let unified = text.replace("\\\\", "/").replace('\\', "/");
    let lower = unified.to_ascii_lowercase();
    let needle = format!("{}/", root.to_ascii_lowercase());
    let mut out = String::with_capacity(unified.len());
    let mut at = 0;
    while let Some(found) = lower[at..].find(&needle) {
        out.push_str(&unified[at..at + found]);
        at += found + needle.len();
    }
    if at == 0 {
        // Nothing was under the project: keep the original separators.
        return text.to_string();
    }
    out.push_str(&unified[at..]);
    out
}

/// "Worked for 42s · 6 steps · 1 failed"; "6 steps" when the steps saved no times.
pub(crate) fn fold_label(steps: usize, secs: Option<f32>, failed: usize) -> String {
    let mut label = match secs {
        Some(secs) => {
            let secs = secs.round().max(1.0) as u64;
            let took = if secs < 60 { format!("{secs}s") } else { format!("{}m {}s", secs / 60, secs % 60) };
            format!("Worked for {took} \u{b7} {steps} steps")
        }
        None => format!("{steps} steps"),
    };
    if failed > 0 {
        label.push_str(&format!(" \u{b7} {failed} failed"));
    }
    label
}

/// The line a finished tool row shows from its result summary: the command for
/// a shell run, whose summary opens with `cwd: ...`, otherwise the first line.
pub(crate) fn summary_title(summary: &str) -> String {
    let mut lines = summary.lines().map(str::trim).filter(|l| !l.is_empty());
    let first = lines.next().unwrap_or("");
    let line = if first.starts_with("cwd: ") { lines.next().unwrap_or(first) } else { first };
    line.chars().take(120).collect()
}

#[cfg(test)]
mod step_tests {
    use super::{describe_step, relative_to, summary_title};
    use crate::theme::Icon;
    use std::path::Path;

    #[::core::prelude::v1::test]
    fn a_codex_command_reads_as_the_command_inside_its_shell() {
        let step = describe_step(
            "Provider",
            r#"$ "C:\\WINDOWS\\System32\\WindowsPowerShell\\v1.0\\powershell.exe" -Command 'cargo test'"#,
            false,
            None,
        );
        assert_eq!((step.icon, step.text.as_str(), step.mono), (Icon::Terminal, "cargo test", true));
    }

    #[::core::prelude::v1::test]
    fn an_edit_names_the_file_relative_to_the_project() {
        let root = Path::new(r"C:\Users\me\app");
        let done = describe_step("Provider", r"Editing C:\Users\me\app\src\lib.rs", false, Some(root));
        assert_eq!((done.icon, done.text.as_str()), (Icon::SquarePen, "Edited"));
        assert_eq!(done.detail.as_deref(), Some("src/lib.rs"));
        let live = describe_step("Provider", r"Editing C:\Users\me\app\src\lib.rs", true, Some(root));
        assert_eq!(live.text, "Editing");
    }

    #[::core::prelude::v1::test]
    fn zest_tools_get_a_verb_and_unknown_ones_a_readable_name() {
        let read = describe_step("read_file", "src/main.rs", false, None);
        assert_eq!((read.icon, read.text.as_str()), (Icon::Eye, "Read"));
        assert_eq!(describe_step("bash", "$ npm test", false, None).text, "npm test");
        assert_eq!(describe_step("mcp__github__create_issue", "", false, None).text, "Create issue");
    }

    #[::core::prelude::v1::test]
    fn paths_outside_the_project_stay_whole() {
        let root = Path::new("/work/app");
        assert_eq!(relative_to("/work/app/src/a.rs", Some(root)), "src/a.rs");
        assert_eq!(relative_to("/work/other/a.rs", Some(root)), "/work/other/a.rs");
        assert_eq!(relative_to("/WORK/APP/b.rs", Some(root)), "b.rs");
        let verbatim = Path::new(r"\\?\C:\Users\me\app");
        assert_eq!(relative_to(r"C:\Users\me\app\.env", Some(verbatim)), ".env");
    }

    #[::core::prelude::v1::test]
    fn a_fold_says_how_long_the_work_took() {
        assert_eq!(super::fold_label(6, Some(42.4), 0), "Worked for 42s \u{b7} 6 steps");
        assert_eq!(super::fold_label(3, Some(185.0), 1), "Worked for 3m 5s \u{b7} 3 steps \u{b7} 1 failed");
        assert_eq!(super::fold_label(2, None, 0), "2 steps");
    }

    #[::core::prelude::v1::test]
    fn a_shell_summary_is_titled_by_its_command_not_its_cwd() {
        assert_eq!(summary_title("cwd: D:\\app\n$ cargo test\nexit 0"), "$ cargo test");
        assert_eq!(summary_title("Wrote 3 lines"), "Wrote 3 lines");
    }
}

/// The icon for a tool or recorded step.
pub(crate) fn trace_icon(name: &str) -> crate::theme::Icon {
    use crate::theme::Icon;
    let name = name.to_ascii_lowercase();
    match name.as_str() {
        "bash" | "shell" | "run_command" | "command" => Icon::Terminal,
        "edit_file" | "write_file" | "edit" | "write" | "apply_patch" => Icon::Pencil,
        "glob" | "grep" | "search" => Icon::Search,
        "read_file" | "read" => Icon::FileText,
        "list_dir" | "ls" => Icon::Files,
        "web_search" | "web_fetch" | "browser" => Icon::Globe,
        "delegate_external" | "delegate" => Icon::Sparkles,
        "thought" | "thinking" => Icon::Brain,
        "provider" => Icon::Activity,
        _ if name.starts_with("mcp") => Icon::Zap,
        _ if name.starts_with("browser") => Icon::Globe,
        _ => Icon::Wrench,
    }
}

#[cfg(test)]
mod image_source_tests {
    use super::{image_source, ImageSrc};

    #[::core::prelude::v1::test]
    fn local_raster_files_and_data_urls_show_and_the_rest_do_not() {
        let local = if cfg!(windows) { r"C:\out\chart.png" } else { "/out/chart.png" };
        assert!(matches!(image_source(local), Some(ImageSrc::Local(_))));
        let file_url = if cfg!(windows) { "file:///C:/out/chart.jpg" } else { "file:///out/chart.jpg" };
        assert!(matches!(image_source(file_url), Some(ImageSrc::Local(_))));
        // A 1x1 transparent PNG.
        let png = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNkYAAAAAYAAjCB0C8AAAAASUVORK5CYII=";
        assert!(matches!(image_source(png), Some(ImageSrc::Data(_))));
        assert_eq!(image_source("https://x.test/a.png"), Some(ImageSrc::Remote("https://x.test/a.png".into())));
        assert_eq!(image_source("relative/chart.png"), None, "relative paths have no base");
        assert_eq!(image_source(if cfg!(windows) { r"C:\notes.txt" } else { "/notes.txt" }), None);
        assert_eq!(image_source("data:image/svg+xml;base64,PHN2Zz4="), None, "SVG is not a raster format");
        assert_eq!(image_source("data:image/png,raw"), None, "only base64 data URLs");
        assert_eq!(image_source("javascript:alert(1)"), None);
    }
}
