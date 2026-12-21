//! Virtual-key tables, absolute virtual-desktop coordinate conversion,
//! 15 ms paced UTF-16 typing, modifier guard, and keyboard-layout resolution.
//! 1:1 port of `freefall/clients/windows/src/keys.rs`.

use zest_core::computer::{EVENT_TAG, Held, MouseButton};

pub const KEYEVENTF_EXTENDEDKEY: u32 = 0x0001;
pub const KEYEVENTF_KEYUP: u32 = 0x0002;
pub const KEYEVENTF_UNICODE: u32 = 0x0004;
pub const VK_TAB: u16 = 0x09;
pub const VK_RETURN: u16 = 0x0D;
pub const MOUSEEVENTF_MOVE: u32 = 0x0001;
pub const MOUSEEVENTF_WHEEL: u32 = 0x0800;
pub const MOUSEEVENTF_HWHEEL: u32 = 0x1000;
pub const MOUSEEVENTF_VIRTUALDESK: u32 = 0x4000;
pub const MOUSEEVENTF_ABSOLUTE: u32 = 0x8000;
pub const TYPE_GAP_MS: u64 = 15;
pub const EXTRA_INFO: usize = EVENT_TAG;

pub const MODIFIER_VKS: [u16; 8] = [0xA0, 0xA1, 0xA2, 0xA3, 0xA4, 0xA5, 0x5B, 0x5C];

const NAMED: &[(&str, u16)] = &[
    ("delete", 0x08),
    ("backspace", 0x08),
    ("tab", 0x09),
    ("return", 0x0D),
    ("enter", 0x0D),
    ("capslock", 0x14),
    ("escape", 0x1B),
    ("esc", 0x1B),
    ("space", 0x20),
    ("pageup", 0x21),
    ("pagedown", 0x22),
    ("end", 0x23),
    ("home", 0x24),
    ("left", 0x25),
    ("up", 0x26),
    ("right", 0x27),
    ("down", 0x28),
    ("printscreen", 0x2C),
    ("insert", 0x2D),
    ("forwarddelete", 0x2E),
    ("help", 0x2F),
    ("cmd", 0x5B),
    ("win", 0x5B),
    ("rightcmd", 0x5C),
    ("shift", 0xA0),
    ("rightshift", 0xA1),
    ("control", 0xA2),
    ("ctrl", 0xA2),
    ("rightcontrol", 0xA3),
    ("option", 0xA4),
    ("alt", 0xA4),
    ("rightoption", 0xA5),
    ("mute", 0xAD),
    ("volumedown", 0xAE),
    ("volumeup", 0xAF),
    ("nexttrack", 0xB0),
    ("prevtrack", 0xB1),
    ("playpause", 0xB3),
];

const EXTENDED: &[&str] = &[
    "pageup",
    "pagedown",
    "end",
    "home",
    "left",
    "up",
    "right",
    "down",
    "insert",
    "forwarddelete",
    "cmd",
    "win",
    "rightcmd",
    "rightcontrol",
    "rightoption",
    "mute",
    "volumedown",
    "volumeup",
];

pub const EXTENDED_VKS: [u16; 17] = [
    0x21, 0x22, 0x23, 0x24, 0x25, 0x26, 0x27, 0x28, 0x2D, 0x2E, 0x5B, 0x5C, 0xA3, 0xA5, 0xAD, 0xAE,
    0xAF,
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Vk {
    Code(u16),
    NeedsLayout(char),
}

pub fn virtual_key(key: &str) -> Result<Vk, String> {
    let k = key.to_ascii_lowercase();
    if let Some((_, vk)) = NAMED.iter().find(|(n, _)| *n == k) {
        return Ok(Vk::Code(*vk));
    }
    if let Some(n) = k.strip_prefix('f').and_then(|n| n.parse::<u16>().ok()) {
        if (1..=24).contains(&n) {
            return Ok(Vk::Code(0x70 + n - 1));
        }
    }
    let mut chars = k.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) if c.is_ascii_alphanumeric() => Ok(Vk::Code(c.to_ascii_uppercase() as u16)),
        (Some(c), None) => Ok(Vk::NeedsLayout(c)),
        _ => Err(format!("unsupported Windows key: {key}")),
    }
}

pub fn is_extended(key: &str) -> bool {
    EXTENDED.contains(&key.to_ascii_lowercase().as_str())
}

pub fn button_flags(b: MouseButton) -> (u32, u32) {
    match b {
        MouseButton::Left => (0x0002, 0x0004),
        MouseButton::Right => (0x0008, 0x0010),
        MouseButton::Middle => (0x0020, 0x0040),
    }
}

/// Convert a virtual desktop pixel coordinate into `SendInput`'s `0..=65535` space.
pub fn absolute(point: f64, origin: i32, size: i32) -> Result<i32, String> {
    let pixel = point.floor() as i64 - origin as i64;
    if !(0 < size && size <= 65536 && 0 <= pixel && pixel < size as i64) {
        return Err("pointer outside the addressable Windows desktop".into());
    }
    Ok((((pixel as f64 + 0.5) * 65536.0 / size as f64) - 0.5).ceil() as i32)
}

/// Convert scroll lines (positive = down/right in our `Command::Scroll`) to Windows wheel units.
/// Windows `WM_MOUSEWHEEL` uses positive = up, so vertical sign flips; `WM_MOUSEHWHEEL` uses positive = right.
pub fn vertical_wheel_delta(dy_lines: i32) -> Option<i16> {
    let units = (-(dy_lines as i64)).checked_mul(40)?;
    i16::try_from(units).ok()
}

pub fn horizontal_wheel_delta(dx_lines: i32) -> Option<i16> {
    let units = (dx_lines as i64).checked_mul(40)?;
    i16::try_from(units).ok()
}

pub fn held_vks(held: &Held) -> Vec<u16> {
    held.keys
        .iter()
        .filter_map(|k| match virtual_key(k) {
            Ok(Vk::Code(vk)) => Some(vk),
            _ => None,
        })
        .collect()
}

pub fn modifier_guard(is_down: &dyn Fn(u16) -> bool, agent_holds: &[u16]) -> Result<(), String> {
    if MODIFIER_VKS
        .iter()
        .any(|vk| !agent_holds.contains(vk) && is_down(*vk))
    {
        return Err("Release Shift, Ctrl, Alt, and Win keys and retry.".into());
    }
    Ok(())
}

pub fn layout_vk(c: char, scan: i16) -> Result<u16, String> {
    if scan == -1 {
        return Err(format!("key {c:?} is not on the target's keyboard layout"));
    }
    let [vk, _shift] = (scan as u16).to_le_bytes();
    Ok(vk as u16)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Typed {
    Key(u16),
    Unit(u16),
}

pub fn typed(text: &str) -> Vec<Typed> {
    let mut out = Vec::new();
    let mut buf = [0u16; 2];
    for ch in text.replace("\r\n", "\n").chars() {
        match ch {
            '\n' | '\r' => out.push(Typed::Key(VK_RETURN)),
            '\t' => out.push(Typed::Key(VK_TAB)),
            _ => out.extend(ch.encode_utf16(&mut buf).iter().map(|&u| Typed::Unit(u))),
        }
    }
    out
}

#[derive(Debug, Default)]
pub struct HeldLayout<L>(Option<L>);

impl<L: Copy> HeldLayout<L> {
    pub fn for_batch(&self, front: L) -> L {
        self.0.unwrap_or(front)
    }

    pub fn after_batch(&mut self, held: &Held, used: L) {
        self.0 = (!held.is_empty()).then_some(used);
    }

    pub fn for_release(&mut self, front: L) -> L {
        self.0.take().unwrap_or(front)
    }
}
