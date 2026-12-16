//! The Workbench beside the chat: Changes, Files, Jobs and the other project
//! tools open in a resizable panel to the right of the conversation, so the
//! chat stays in view while you look at what it did. The full-page Workbench
//! is still there for room (**Open as page**).
use super::chrome::WORKBENCH;
use super::*;
use crate::theme::{Icon, alpha};

/// Narrowest the panel and the chat beside it may get.
const MIN_DOCK: f32 = 340.;
const MIN_CHAT: f32 = 420.;
pub(super) const DEFAULT_DOCK: f32 = 520.;

/// What a drag on the panel's edge carries.
#[derive(Clone)]
struct DockEdge;

struct NoPreview;
impl Render for NoPreview {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
    }
}

/// The panel's width for a pointer at `pointer_x` in a row spanning
/// `left..left + row_width`: the panel takes what is right of the pointer,
/// leaving both sides at least their minimum.
pub(super) fn dock_width_at(pointer_x: f32, left: f32, row_width: f32) -> f32 {
    let wanted = left + row_width - pointer_x;
    clamp_dock(wanted, row_width)
}

pub(super) fn clamp_dock(width: f32, row_width: f32) -> f32 {
    let most = (row_width - MIN_CHAT).max(MIN_DOCK);
    width.clamp(MIN_DOCK, most)
}

impl Workspace {
    /// A Workbench tool is on screen, as a page or beside the chat. Loaders
    /// that finish later use this to decide whether to redraw.
    pub(super) fn shows(&self, panel: Panel) -> bool {
        self.panel == panel || (self.panel == Panel::Chat && self.dock == Some(panel))
    }

    /// Opens `tool` beside the chat, leaving any page for the chat first.
    pub(super) fn open_dock(&mut self, tool: Panel, window: &mut Window, cx: &mut Context<Self>) {
        if self.panel != Panel::Chat {
            // The old tool would load on the way back; it is about to be replaced.
            self.dock = None;
            self.page(Panel::Chat, window, cx);
        }
        self.dock = Some(tool);
        self.dock_last = tool;
        self.report_epoch += 1;
        self.projects.refresh_task = None;
        self.report.clear();
        self.load_panel(tool, window, cx);
        cx.notify();
    }

    pub(super) fn close_dock(&mut self, cx: &mut Context<Self>) {
        if let Some(tool) = self.dock.take() {
            self.dock_last = tool;
        }
        cx.notify();
    }

    /// The header's Workbench button and Ctrl+Alt+B: a full Workbench page
    /// moves beside the chat; otherwise the panel opens on its last tool or closes.
    pub(super) fn toggle_dock(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if WORKBENCH.iter().any(|(p, _, _)| *p == self.panel) {
            // Same state, other place: no reload, so an open file stays open.
            let tool = self.panel;
            self.panel = Panel::Chat;
            self.dock = Some(tool);
            self.dock_last = tool;
            cx.notify();
        } else if self.panel == Panel::Chat && self.dock.is_some() {
            self.close_dock(cx);
        } else {
            self.open_dock(self.dock_last, window, cx);
        }
    }

    /// Shows `tool` without leaving where the user is: on its full page when a
    /// Workbench page is open, else beside the chat. The caller loads it.
    pub(super) fn reveal_tool(&mut self, tool: Panel) {
        if WORKBENCH.iter().any(|(p, _, _)| *p == self.panel) {
            self.panel = tool;
        } else {
            self.panel = Panel::Chat;
            self.dock = Some(tool);
            self.dock_last = tool;
        }
    }

    /// The chat with the panel beside it, and the edge between them that resizes it.
    pub(super) fn with_dock(&self, chat: Div, tool: Panel, cx: &mut Context<Self>) -> AnyElement {
        let width = self.dock_width;
        let edge = div()
            .id("dock-edge")
            .role(Role::Splitter)
            .aria_label("Resize Workbench panel")
            .aria_value(format!("{width:.0} pixels"))
            .tab_index(0)
            .group("dock-edge")
            .flex_none()
            .w(px(7.))
            .my(px(18.))
            .cursor_col_resize()
            .flex()
            .justify_center()
            .child(
                div()
                    .w(px(2.))
                    .h_full()
                    .rounded(px(1.))
                    .group_hover("dock-edge", |s| s.bg(rgb(theme::primary()))),
            )
            .on_key_down(cx.listener(|ws, event: &KeyDownEvent, window, cx| {
                let step = match event.keystroke.key.as_str() {
                    "left" => 24.,
                    "right" => -24.,
                    "home" => f32::MAX,
                    "end" => -f32::MAX,
                    _ => return,
                };
                let row = f32::from(window.viewport_size().width);
                ws.dock_width = clamp_dock(ws.dock_width + step, row);
                cx.stop_propagation();
                cx.notify();
            }))
            .on_click(cx.listener(|ws, event: &ClickEvent, _, cx| {
                if event.click_count() == 2 {
                    ws.dock_width = dock::DEFAULT_DOCK;
                    cx.notify();
                }
            }))
            .on_drag(DockEdge, |_, _, _, cx| cx.new(|_| NoPreview));
        div()
            .id("chat-with-dock")
            .flex_1()
            .min_h_0()
            .min_w_0()
            .flex()
            .child(chat.min_w_0())
            .child(edge)
            .child(self.dock_view(tool, cx))
            .on_drag_move::<DockEdge>(cx.listener(|ws, event: &DragMoveEvent<DockEdge>, _, cx| {
                ws.dock_width = dock_width_at(
                    f32::from(event.event.position.x),
                    f32::from(event.bounds.origin.x),
                    f32::from(event.bounds.size.width),
                );
                cx.notify();
            }))
            .into_any_element()
    }

    fn dock_view(&self, tool: Panel, cx: &mut Context<Self>) -> AnyElement {
        let label = WORKBENCH
            .iter()
            .find(|(p, _, _)| *p == tool)
            .map_or("Workbench", |(_, label, _)| *label);
        let count = WORKBENCH.len();
        let tabs = div()
            .id("dock-tabs")
            .role(Role::TabList)
            .aria_label("Workbench tools")
            .aria_orientation(accesskit::Orientation::Horizontal)
            .flex()
            .flex_wrap()
            .gap(px(2.))
            .children(
                WORKBENCH
                    .iter()
                    .enumerate()
                    .map(|(index, &(panel, name, glyph))| {
                        let active = panel == tool;
                        ui::icon_button(
                            SharedString::from(format!("dock-tab-{name}")),
                            glyph,
                            name,
                            cx.listener(move |ws, _, w, cx| ws.open_dock(panel, w, cx)),
                        )
                        .role(Role::Tab)
                        .aria_selected(active)
                        .aria_position_in_set(index + 1)
                        .aria_size_of_set(count)
                        .when(active, |d| {
                            d.bg(rgb(theme::secondary()))
                                .text_color(rgb(theme::foreground()))
                        })
                        .on_key_down(cx.listener(
                            move |ws, event: &KeyDownEvent, window, cx| {
                                let target = match event.keystroke.key.as_str() {
                                    "left" => (index + count - 1) % count,
                                    "right" => (index + 1) % count,
                                    "home" => 0,
                                    "end" => count - 1,
                                    _ => return,
                                };
                                cx.stop_propagation();
                                ws.open_dock(WORKBENCH[target].0, window, cx);
                            },
                        ))
                    }),
            );
        let header = div()
            .flex()
            .flex_col()
            .gap(px(6.))
            .px_3()
            .pt(px(10.))
            .pb(px(8.))
            .border_b_1()
            .border_color(rgb(theme::canvas_line()))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .text_size(px(13.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(label),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(2.))
                            .child(ui::icon_button(
                                "dock-expand",
                                Icon::Maximize2,
                                "Open as page",
                                cx.listener(move |ws, _, _, cx| {
                                    ws.dock = None;
                                    ws.panel = tool;
                                    cx.notify();
                                }),
                            ))
                            .child(ui::icon_button(
                                "dock-close",
                                Icon::X,
                                "Close Workbench panel",
                                cx.listener(|ws, _, _, cx| ws.close_dock(cx)),
                            )),
                    ),
            )
            .child(tabs);
        div()
            .id("workbench-dock")
            .role(Role::Complementary)
            .aria_label("Workbench")
            .flex_none()
            .w(px(self.dock_width))
            .min_h_0()
            .mt(px(6.))
            .mb_2()
            .mr_2()
            .flex()
            .flex_col()
            .rounded(px(12.))
            .border_1()
            .border_color(alpha(theme::foreground(), 0.14))
            .bg(self.surfaces().canvas)
            .overflow_hidden()
            .child(header)
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .px_3()
                    .pt_3()
                    .flex()
                    .flex_col()
                    .child(self.panel_body_for(tool, "dock-body", cx)),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::{MIN_CHAT, MIN_DOCK, clamp_dock, dock_width_at};

    #[test]
    fn the_panel_takes_what_is_right_of_the_pointer_within_limits() {
        // A 1200 px row starting at x = 300.
        assert_eq!(dock_width_at(1000., 300., 1200.), 500.);
        assert_eq!(
            dock_width_at(1450., 300., 1200.),
            MIN_DOCK,
            "never narrower than its minimum"
        );
        assert_eq!(
            dock_width_at(320., 300., 1200.),
            1200. - MIN_CHAT,
            "the chat keeps its minimum"
        );
    }

    #[test]
    fn a_narrow_window_still_gets_a_usable_panel() {
        assert_eq!(clamp_dock(520., 600.), MIN_DOCK);
    }
}
