//! Single-RPC cached UI Automation tree reader & pattern executor, 1:1 port of
//! `freefall/clients/windows/src/uia.rs` and `freefall/clients/windows/src/win/ax.rs`.

use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, IUIAutomation3, IUIAutomationCacheRequest, IUIAutomationElement,
    IUIAutomationExpandCollapsePattern, IUIAutomationInvokePattern,
    IUIAutomationLegacyIAccessiblePattern, IUIAutomationSelectionItemPattern,
    IUIAutomationTogglePattern, IUIAutomationValuePattern, TreeScope_Subtree,
    UIA_AutomationIdPropertyId, UIA_BoundingRectanglePropertyId, UIA_ClassNamePropertyId,
    UIA_ControlTypePropertyId, UIA_ExpandCollapsePatternId, UIA_HasKeyboardFocusPropertyId,
    UIA_HelpTextPropertyId, UIA_InvokePatternId, UIA_IsDialogPropertyId, UIA_IsEnabledPropertyId,
    UIA_IsOffscreenPropertyId, UIA_IsPasswordPropertyId, UIA_LegacyIAccessiblePatternId,
    UIA_NamePropertyId, UIA_PROPERTY_ID, UIA_ProcessIdPropertyId, UIA_SelectionItemPatternId,
    UIA_TogglePatternId, UIA_ValuePatternId, UIA_WindowIsModalPropertyId,
};
use windows::core::{BSTR, Interface};
use zest_core::computer::{AxAction, AxElement, AxNode, CaptureScope, TargetBinding};

use super::probe;
use super::winlist;

const MAX_NODES: usize = 3000;
const MAX_DEPTH: usize = 40;
const MAX_VALUE_CHARS: usize = 200;

fn err(what: &'static str) -> impl Fn(windows::core::Error) -> String {
    move |e| format!("uia: {what}: {e}")
}

fn role_name(control_type: i32) -> &'static str {
    match control_type {
        50000 | 50031 => "button",
        50002 => "checkbox",
        50003 => "combobox",
        50004 => "edit",
        50005 => "hyperlink",
        50006 => "image",
        50007 => "listitem",
        50011 => "menuitem",
        50013 => "radiobutton",
        50015 | 50016 => "slider",
        50019 => "tabitem",
        50020 => "text",
        50024 => "treeitem",
        50029 => "dataitem",
        50030 => "document",
        50032 => "window",
        _ => "group",
    }
}

unsafe fn cached_bool(e: &IUIAutomationElement, id: UIA_PROPERTY_ID) -> bool {
    unsafe { e.GetCachedPropertyValue(id) }
        .ok()
        .and_then(|v| bool::try_from(&v).ok())
        .unwrap_or(false)
}

pub struct WinAx {
    uia: IUIAutomation,
    cache: IUIAutomationCacheRequest,
    /// Live elements from the latest cached read, indexed by `runtime_id[0]` synthetic handle.
    store: Vec<(IUIAutomationElement, u32, bool)>,
}

impl WinAx {
    pub fn new() -> Result<WinAx, String> {
        unsafe {
            let uia: IUIAutomation = CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)
                .map_err(err("CUIAutomation"))?;
            // Turn AutoSetFocus off when IUIAutomation3 is available so Background pattern calls
            // don't forcefully yank foreground focus.
            if let Ok(uia3) = uia.cast::<IUIAutomation3>() {
                let _ = uia3.SetAutoSetFocus(false);
            }
            let cache = uia.CreateCacheRequest().map_err(err("cache request"))?;
            for id in [
                UIA_BoundingRectanglePropertyId,
                UIA_ProcessIdPropertyId,
                UIA_ControlTypePropertyId,
                UIA_NamePropertyId,
                UIA_IsEnabledPropertyId,
                UIA_IsOffscreenPropertyId,
                UIA_HasKeyboardFocusPropertyId,
                UIA_AutomationIdPropertyId,
                UIA_HelpTextPropertyId,
                UIA_IsPasswordPropertyId,
            ] {
                cache.AddProperty(id).map_err(err("cache property"))?;
            }
            for id in [
                UIA_ClassNamePropertyId,
                UIA_WindowIsModalPropertyId,
                UIA_IsDialogPropertyId,
            ] {
                let _ = cache.AddProperty(id);
            }
            cache
                .SetTreeScope(TreeScope_Subtree)
                .map_err(err("tree scope"))?;
            cache
                .SetTreeFilter(&uia.ControlViewCondition().map_err(err("control view"))?)
                .map_err(err("tree filter"))?;
            Ok(WinAx {
                uia,
                cache,
                store: Vec::new(),
            })
        }
    }

    /// Read accessibility nodes for `scope` mapped into frame pixels `[frame_w, frame_h]`.
    /// Returns `(nodes, password_visible)`.
    pub fn read_tree(
        &mut self,
        scope: CaptureScope,
        region: [f64; 4],
        frame: [u32; 2],
        exclude_pid: u32,
    ) -> Result<(Vec<AxNode>, bool), String> {
        self.store.clear();
        let mut nodes = Vec::new();
        let mut password_visible = false;

        match scope {
            CaptureScope::Private { target } => {
                if target.start_time != 0
                    && probe::start_time(target.pid) != Some(target.start_time)
                {
                    return Err("uia: bound application exited".into());
                }
                let live_windows = probe::windows();
                let classes: Vec<(isize, String)> = winlist::paint_order(&live_windows, target)
                    .into_iter()
                    .rev()
                    .map(|(hwnd, _)| (hwnd, probe::class_name(probe::hwnd(hwnd))))
                    .collect();
                let class_refs: Vec<(isize, &str)> =
                    classes.iter().map(|(h, c)| (*h, c.as_str())).collect();
                for hwnd in winlist::ax_windows(&class_refs) {
                    let (pid, root_hwnd) = probe::owner_of(probe::hwnd(hwnd));
                    if pid != target.pid {
                        continue;
                    }
                    self.read_hwnd(
                        root_hwnd,
                        Some(target),
                        region,
                        frame,
                        MAX_NODES,
                        &mut nodes,
                        &mut password_visible,
                    );
                }
            }
            CaptureScope::FullScreen { display_id } => {
                let wins: Vec<_> = probe::windows()
                    .into_iter()
                    .filter(|w| {
                        !w.minimized
                            && !w.cloaked
                            && w.pid != exclude_pid
                            && w.display_id == display_id
                            && !w.title.starts_with("Zest  /  Computer")
                            && !winlist::is_shell_window(&w.class_name)
                            && !winlist::is_excluded_process(&w.app)
                    })
                    .take(8)
                    .collect();
                let per_win = (MAX_NODES / wins.len().max(1)).max(350);
                for w in wins {
                    if self.store.len() >= MAX_NODES {
                        break;
                    }
                    let (_, root_hwnd) = probe::owner_of(probe::hwnd(w.hwnd));
                    let limit = (self.store.len() + per_win).min(MAX_NODES);
                    self.read_hwnd(
                        root_hwnd,
                        None,
                        region,
                        frame,
                        limit,
                        &mut nodes,
                        &mut password_visible,
                    );
                }
            }
        }

        Ok((nodes, password_visible))
    }

    #[allow(clippy::too_many_arguments)]
    fn read_hwnd(
        &mut self,
        root_hwnd: isize,
        expected_target: Option<TargetBinding>,
        region: [f64; 4],
        frame: [u32; 2],
        store_limit: usize,
        out: &mut Vec<AxNode>,
        password_visible: &mut bool,
    ) {
        let root = match unsafe {
            self.uia
                .ElementFromHandleBuildCache(probe::hwnd(root_hwnd), &self.cache)
        } {
            Ok(r) => r,
            Err(_) => return,
        };
        self.walk_cached(
            &root,
            root_hwnd,
            expected_target,
            region,
            frame,
            store_limit,
            false,
            None,
            0,
            out,
            password_visible,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn walk_cached(
        &mut self,
        e: &IUIAutomationElement,
        hwnd: isize,
        expected_target: Option<TargetBinding>,
        region: [f64; 4],
        frame: [u32; 2],
        store_limit: usize,
        under_password: bool,
        overlay_tag: Option<&str>,
        depth: usize,
        out: &mut Vec<AxNode>,
        password_visible: &mut bool,
    ) {
        if self.store.len() >= store_limit || depth > MAX_DEPTH {
            return;
        }
        unsafe {
            let control_type = e.CachedControlType().map(|c| c.0).unwrap_or(0);
            let is_password = e.CachedIsPassword().map(|b| b.as_bool()).unwrap_or(true);
            let is_offscreen = e.CachedIsOffscreen().map(|b| b.as_bool()).unwrap_or(false);
            let r = e.CachedBoundingRectangle().unwrap_or_default();
            let rect_w = (r.right - r.left) as f64;
            let rect_h = (r.bottom - r.top) as f64;
            let pid = e.CachedProcessId().unwrap_or(0) as u32;

            if is_password {
                if !is_offscreen && rect_w > 0.0 && rect_h > 0.0 {
                    *password_visible = true;
                }
                // Never read value or descend into a password subtree!
                return;
            }
            if under_password {
                return;
            }
            if let Some(target) = expected_target {
                if pid != 0 && pid != target.pid {
                    return;
                }
            }

            let class_name = e
                .CachedClassName()
                .map(|s| s.to_string())
                .unwrap_or_default();
            let is_dialog = cached_bool(e, UIA_IsDialogPropertyId)
                || cached_bool(e, UIA_WindowIsModalPropertyId)
                || (control_type == 50032 && class_name == "#32770");
            let is_menu = control_type == 50009 || class_name == "#32768";
            let next_tag = if is_menu {
                Some("in open menu")
            } else if is_dialog {
                Some("in open dialog")
            } else {
                overlay_tag
            };

            let handle_idx = self.store.len();
            self.store.push((e.clone(), pid, is_password));

            let sx = frame[0].max(1) as f64 / region[2].max(1.0);
            let sy = frame[1].max(1) as f64 / region[3].max(1.0);
            let rect_px = [
                (r.left as f64 - region[0]) * sx,
                (r.top as f64 - region[1]) * sy,
                rect_w * sx,
                rect_h * sy,
            ];

            let mut value = String::new();
            // Read current value only for plain editable fields/comboboxes (never passwords/documents)
            if matches!(control_type, 50004 | 50003) && !is_offscreen {
                if let Ok(p) =
                    e.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
                {
                    if let Ok(v) = p.CurrentValue() {
                        value = v.to_string().chars().take(MAX_VALUE_CHARS).collect();
                    }
                }
            }

            let name = e.CachedName().map(|s| s.to_string()).unwrap_or_default();
            let automation_id = e
                .CachedAutomationId()
                .map(|s| s.to_string())
                .unwrap_or_default();
            let enabled = e.CachedIsEnabled().map(|b| b.as_bool()).unwrap_or(false);
            let focused = e
                .CachedHasKeyboardFocus()
                .map(|b| b.as_bool())
                .unwrap_or(false);

            out.push(AxNode {
                runtime_id: vec![handle_idx as i32],
                hwnd,
                pid,
                role: role_name(control_type).to_string(),
                name,
                value,
                automation_id,
                rect_px,
                enabled,
                focused,
                offscreen: is_offscreen,
                password: false,
                overlay_tag: next_tag.map(str::to_string),
            });

            if depth < MAX_DEPTH && self.store.len() < store_limit {
                if let Ok(children) = e.GetCachedChildren() {
                    let n = children.Length().unwrap_or(0);
                    for i in 0..n {
                        if self.store.len() >= store_limit {
                            break;
                        }
                        if let Ok(child) = children.GetElement(i) {
                            self.walk_cached(
                                &child,
                                hwnd,
                                expected_target,
                                region,
                                frame,
                                store_limit,
                                false,
                                next_tag,
                                depth + 1,
                                out,
                                password_visible,
                            );
                        }
                    }
                }
            }
        }
    }

    /// Execute an accessibility pattern (`press #N`, `focus #N`, `type #N "..."`).
    pub fn act(
        &self,
        element: &AxElement,
        action: &AxAction,
        background: bool,
    ) -> Result<&'static str, String> {
        let idx = element
            .node
            .runtime_id
            .first()
            .copied()
            .and_then(|v| usize::try_from(v).ok())
            .ok_or("stale_target")?;
        let (live, _pid, is_pw) = self.store.get(idx).ok_or("stale_target")?;
        if *is_pw || element.node.password {
            return Err("bad_command: password fields are never read or acted on".into());
        }

        let is_field = matches!(element.node.role.as_str(), "edit" | "combobox" | "document");
        if background {
            let wants_focus = match action {
                AxAction::Focus => true,
                AxAction::Press => is_field,
                AxAction::Insert(_) => false,
            };
            if wants_focus {
                return Err(
                    "background_focus: focusing steals foreground in Background mode; use Drive mode or coordinates"
                        .into(),
                );
            }
        }

        unsafe {
            match action {
                AxAction::Focus => {
                    live.SetFocus().map_err(err("SetFocus"))?;
                    Ok("ax-focus")
                }
                AxAction::Insert(text) => {
                    let pat = live
                        .GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
                        .map_err(|_| "bad_command: element does not support ValuePattern")?;
                    if pat.CurrentIsReadOnly().map(|b| b.as_bool()).unwrap_or(true) {
                        return Err("bad_command: the field is read-only".into());
                    }
                    let current = pat
                        .CurrentValue()
                        .map(|v| v.to_string())
                        .unwrap_or_default();
                    let next = format!("{current}{text}");
                    pat.SetValue(&BSTR::from(next.as_str()))
                        .map_err(err("SetValue"))?;
                    Ok("ax-value")
                }
                AxAction::Press => {
                    if let Ok(p) =
                        live.GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId)
                    {
                        p.Invoke().map_err(err("Invoke"))?;
                        return Ok("ax-press");
                    }
                    if let Ok(p) =
                        live.GetCurrentPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId)
                    {
                        p.Toggle().map_err(err("Toggle"))?;
                        return Ok("ax-press");
                    }
                    if let Ok(p) = live.GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(
                        UIA_SelectionItemPatternId,
                    ) {
                        p.Select().map_err(err("Select"))?;
                        return Ok("ax-press");
                    }
                    if let Ok(p) = live.GetCurrentPatternAs::<IUIAutomationExpandCollapsePattern>(
                        UIA_ExpandCollapsePatternId,
                    ) {
                        p.Expand().map_err(err("Expand"))?;
                        return Ok("ax-press");
                    }
                    if is_field {
                        live.SetFocus().map_err(err("SetFocus"))?;
                        return Ok("ax-focus");
                    }
                    if let Ok(p) = live
                        .GetCurrentPatternAs::<IUIAutomationLegacyIAccessiblePattern>(
                            UIA_LegacyIAccessiblePatternId,
                        )
                    {
                        if p.CurrentDefaultAction()
                            .is_ok_and(|a| !a.to_string().is_empty())
                        {
                            p.DoDefaultAction().map_err(err("DoDefaultAction"))?;
                            return Ok("ax-press");
                        }
                    }
                    Err("bad_command: element has no Invoke/Toggle/Select/Expand pattern".into())
                }
            }
        }
    }
}
