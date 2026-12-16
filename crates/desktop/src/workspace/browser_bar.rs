//! The Browser panel's toolbar: back, forward and reload, an address field
//! that takes an address or a search, and the page's link for the clipboard or
//! the person's own browser. A web link clicked in the chat opens here too.
use super::*;
use crate::browser_pane::{self, Go};
use crate::theme::Icon;

/// The address field, and the address it last showed. It reads as one line
/// until clicked, then edits with the address selected.
pub(super) struct AddressBar {
    pub(super) field: Entity<Composer>,
    shown: String,
    editing: bool,
}

impl AddressBar {
    pub(super) fn new(window: &mut Window, cx: &mut Context<Workspace>) -> Self {
        let field = cx.new(Composer::new);
        field.update(cx, |field, _| field.placeholder = "Search or type an address");
        cx.subscribe_in(&field, window, |ws, _, event: &ComposerEvent, window, cx| {
            if let ComposerEvent::Send { text, .. } | ComposerEvent::Steer { text, .. } = event
                && let Some(url) = browser_pane::address(text)
            {
                ws.open_in_browser(url, cx);
                window.blur(cx);
            }
        })
        .detach();
        let focus = field.read(cx).focus.clone();
        cx.on_focus_in(&focus, window, |ws, _, cx| {
            ws.address.editing = true;
            cx.notify();
        })
        .detach();
        // Leaving the field without Enter puts the page's address back.
        cx.on_blur(&focus, window, |ws, _, cx| {
            ws.address.editing = false;
            set_field(&ws.address.field, &ws.address.shown, cx);
            cx.notify();
        })
        .detach();
        Self { field, shown: String::new(), editing: false }
    }
}

impl Workspace {
    /// Opens `url` in the active chat's Zest Browser, showing its panel.
    pub(super) fn open_in_browser(&mut self, url: String, cx: &mut Context<Self>) {
        if self.chats[&self.active].read(cx).native.is_none() {
            cx.open_url(&url);
            return;
        }
        if browser_pane::EMBEDS && !self.shows(Panel::Browser) {
            self.reveal_tool(Panel::Browser);
        }
        set_field(&self.address.field, &url, cx);
        self.address.shown = url.clone();
        self.chat(cx).browser().open(url);
        cx.notify();
    }

    /// Redraws the Browser panel as its page loads, moves or closes.
    pub(super) fn watch_pages(&mut self, cx: &mut Context<Self>) {
        let mut changes = crate::web_content::page_changes();
        cx.spawn(async move |this, cx| {
            while changes.changed().await.is_ok() {
                let open = this.update(cx, |ws, cx| {
                    if ws.shows(Panel::Browser) {
                        cx.notify();
                    }
                });
                if open.is_err() {
                    break;
                }
            }
        })
        .detach();
    }

    /// Puts the page's address in the field, unless someone is typing there.
    pub(super) fn sync_address(&mut self, window: &Window, cx: &mut Context<Self>) {
        if !self.shows(Panel::Browser) || self.chats[&self.active].read(cx).native.is_none() {
            return;
        }
        let url = self.chat(cx).browser().page().map(|page| page.url).unwrap_or_default();
        if url == self.address.shown || self.address.editing || self.address.field.read(cx).focus.is_focused(window) {
            return;
        }
        self.address.shown = url.clone();
        set_field(&self.address.field, &url, cx);
    }

    /// The field while editing; otherwise the address on one line, which a
    /// click (or Enter, from the keyboard) turns into the field.
    fn address_field(&self, cx: &mut Context<Self>) -> AnyElement {
        if self.address.editing {
            return self.address.field.clone().into_any_element();
        }
        let shown = self.address.shown.clone();
        let label = if shown.is_empty() {
            "Address. Search or type an address".to_owned()
        } else {
            format!("Address: {shown}")
        };
        div()
            .id("browser-address")
            .role(Role::Button)
            .aria_label(SharedString::from(label))
            .tab_index(0)
            .cursor_text()
            .h(px(30.))
            .px(px(10.))
            .flex()
            .items_center()
            .rounded(px(8.))
            .bg(rgb(theme::input_bg()))
            .border_1()
            .border_color(rgb(theme::border()))
            .hover(|style| style.bg(rgb(theme::input_hover())))
            .focus_visible(|style| style.border_color(rgb(theme::primary())))
            .text_size(px(13.))
            .child(if shown.is_empty() {
                div().truncate().text_color(rgb(theme::muted_foreground())).child("Search or type an address")
            } else {
                div().truncate().text_color(rgb(theme::foreground())).child(shown)
            })
            .on_click(cx.listener(|ws, _, window, cx| {
                let field = ws.address.field.clone();
                field.update(cx, |field, cx| {
                    field.sel = 0..field.text.len();
                    cx.notify();
                });
                ws.address.editing = true;
                let focus = field.read(cx).focus.clone();
                window.focus(&focus, cx);
                cx.notify();
            }))
            .into_any_element()
    }

    pub(super) fn browser_bar(&self, cx: &mut Context<Self>) -> AnyElement {
        let browser = self.chat(cx).browser();
        let page = browser.page();
        let open = page.is_some();
        let loading = page.as_ref().is_some_and(|page| page.loading);
        let url = page.map(|page| page.url).filter(|url| !url.is_empty());
        let address = self.address_field(cx);
        let step = |id: &'static str, glyph: Icon, label: &'static str, go: Go| {
            let browser = browser.clone();
            ui::icon_button(id, glyph, label, move |_, _, _| {
                browser.go(&go);
            })
            .when(!open, |button| button.opacity(0.4))
        };
        let link = |id: &'static str, glyph: Icon, label: &'static str, copy: bool| {
            let target = url.clone();
            ui::icon_button(
                id,
                glyph,
                label,
                cx.listener(move |ws, _, _, cx| {
                    let Some(url) = target.clone() else { return };
                    if copy {
                        cx.write_to_clipboard(ClipboardItem::new_string(url));
                        ws.toast(ToastKind::Info, "Link copied", cx);
                    } else {
                        cx.open_url(&url);
                    }
                }),
            )
            .when(url.is_none(), |button| button.opacity(0.4))
        };
        div()
            .id("browser-bar")
            .role(Role::Toolbar)
            .aria_label("Browser")
            .flex_none()
            .flex()
            .items_center()
            .gap_1()
            .px_2()
            .py_1()
            .border_b_1()
            .border_color(rgb(theme::border()))
            .child(step("browser-back", Icon::ArrowLeft, "Back", Go::Back))
            .child(step("browser-forward", Icon::ArrowRight, "Forward", Go::Forward))
            .child(step("browser-reload", Icon::RefreshCw, "Reload", Go::Reload))
            .child(div().flex_1().min_w_0().child(address))
            .when(loading, |bar| {
                bar.child(
                    div()
                        .id("browser-loading")
                        .role(Role::Status)
                        .aria_label("Loading")
                        .flex_none()
                        .text_size(px(11.5))
                        .text_color(rgb(theme::muted_foreground()))
                        .child("Loading…"),
                )
            })
            .child(link("browser-copy", Icon::Copy, "Copy link", true))
            .child(link("browser-outside", Icon::ExternalLink, "Open in your browser", false))
            .into_any_element()
    }
}
