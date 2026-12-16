//! The app's look: theme palettes, fonts, icons and saved appearance preferences.
//! Colors are read from the active palette at render time, so switching theme repaints the app.

use gpui::prelude::*;
use gpui::*;
use std::borrow::Cow;
use std::cell::Cell;
use std::sync::atomic::{AtomicUsize, Ordering};

pub use crate::icons_generated::Icon;

/// One theme's color tokens.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Palette {
    pub id: &'static str,
    pub name: &'static str,
    pub description: &'static str,
    pub dark: bool,
    pub background: u32,
    pub canvas: u32,
    pub sidebar: u32,
    pub header: u32,
    pub card: u32,
    pub popover: u32,
    pub secondary: u32,
    pub accent: u32,
    pub user_bubble: u32,
    pub border: u32,
    pub foreground: u32,
    pub secondary_foreground: u32,
    pub muted_foreground: u32,
    pub primary: u32,
    pub primary_hover: u32,
    pub link: u32,
    pub destructive: u32,
    /// `muted_foreground` while a wallpaper shows: hints sit straight on the see-through
    /// canvas, so they are lifted to keep reading over the photo.
    pub wallpaper_muted_foreground: u32,
    /// `border` while a wallpaper shows, so lines do not dissolve into the photo.
    pub wallpaper_border: u32,
}

pub const THEMES: [Palette; 3] = [
    Palette {
        id: "zest",
        name: "Zest",
        description: "The default dark canvas.",
        dark: true,
        background: 0x0c0c0e,
        canvas: 0x0f1012,
        sidebar: 0x121314,
        header: 0x121314,
        card: 0x141516,
        popover: 0x16171a,
        secondary: 0x1a1b1d,
        accent: 0x1c1d20,
        user_bubble: 0x1c1e24,
        border: 0x2a2c31,
        foreground: 0xf7f8f8,
        secondary_foreground: 0xd0d6e0,
        muted_foreground: 0x8a8f98,
        primary: 0x5e6ad2,
        primary_hover: 0x828fff,
        link: 0x82a0ff,
        destructive: 0xe5484d,
        wallpaper_muted_foreground: 0xb7bcc5,
        wallpaper_border: 0x383b42,
    },
    Palette {
        id: "nights",
        name: "Nights",
        description: "Midnight purple, magenta, and gold.",
        dark: true,
        background: 0x12081c,
        canvas: 0x1b102c,
        sidebar: 0x160c28,
        header: 0x160c28,
        card: 0x1b102c,
        popover: 0x221436,
        secondary: 0x2a1844,
        accent: 0x2e1a4c,
        user_bubble: 0x2e1648,
        border: 0x4a3270,
        foreground: 0xf3eef8,
        secondary_foreground: 0xe8dcf4,
        muted_foreground: 0xc0a8d4,
        primary: 0xe4458c,
        primary_hover: 0xf05aa0,
        link: 0x7ec8f8,
        destructive: 0xe85a7a,
        wallpaper_muted_foreground: 0xd4c0e4,
        wallpaper_border: 0x6a4a90,
    },
    Palette {
        id: "oceanic",
        name: "Oceanic",
        description: "Clear-sky blues inspired by Ocean, Java's Metal look.",
        dark: false,
        background: 0xeaf6ff,
        canvas: 0xf7fcff,
        sidebar: 0xeef8ff,
        header: 0xeef8ff,
        card: 0xf7fcff,
        popover: 0xfbfdff,
        secondary: 0xdbeeff,
        accent: 0xdbeeff,
        user_bubble: 0xdbeeff,
        border: 0xc9d3dd,
        foreground: 0x0d3151,
        secondary_foreground: 0x0d3151,
        muted_foreground: 0x4c6b89,
        primary: 0x1367c7,
        primary_hover: 0x1e85f0,
        link: 0x1367c7,
        destructive: 0xc22a49,
        wallpaper_muted_foreground: 0x2a4a68,
        wallpaper_border: 0x9dc3ea,
    },
];

static ACTIVE: AtomicUsize = AtomicUsize::new(0);

/// The palette the app is drawing with.
pub fn palette() -> &'static Palette {
    &THEMES[ACTIVE.load(Ordering::Relaxed).min(THEMES.len() - 1)]
}

/// Switches to the theme with `id`; an unknown id falls back to Zest.
pub fn set_theme(id: &str) -> &'static Palette {
    let index = THEMES.iter().position(|t| t.id == id).unwrap_or(0);
    ACTIVE.store(index, Ordering::Relaxed);
    &THEMES[index]
}

/// `a` mixed with `b`, `amount` of the way toward `a` (CSS `color-mix(in srgb, a amount, b)`).
pub fn mix(a: u32, b: u32, amount: f32) -> u32 {
    let channel = |shift: u32| {
        let (x, y) = (((a >> shift) & 0xff) as f32, ((b >> shift) & 0xff) as f32);
        ((x * amount + y * (1. - amount)).round() as u32).min(255) << shift
    };
    channel(16) | channel(8) | channel(0)
}

macro_rules! tokens {
    ($($name:ident),* $(,)?) => {
        $(#[allow(dead_code)] pub fn $name() -> u32 { palette().$name })*
    };
}
tokens!(
    background, canvas, sidebar, header, card, popover, secondary, accent, user_bubble,
    foreground, secondary_foreground, primary, primary_hover, link, destructive,
);

/// Project windows showing a wallpaper. The add-on keeps one wallpaper for the whole
/// machine, so its lifted text and lines apply app-wide, like the theme.
static WALLPAPER_WINDOWS: AtomicUsize = AtomicUsize::new(0);

/// Records that a window started (`true`) or stopped (`false`) showing a wallpaper.
pub fn wallpaper_shown(shown: bool) {
    if shown {
        WALLPAPER_WINDOWS.fetch_add(1, Ordering::Relaxed);
    } else {
        let _ = WALLPAPER_WINDOWS.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1));
    }
}

thread_local! {
    /// Set while the sidebar is built. It stays opaque over a wallpaper, so it keeps the
    /// theme's own muted text and lines.
    static PLAIN: Cell<bool> = const { Cell::new(false) };
}

/// Builds `f` with the theme's own muted text and borders even while a wallpaper shows.
/// Colors are read when elements are built, so wrapping a render call covers its tree.
pub fn without_wallpaper<T>(f: impl FnOnce() -> T) -> T {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            PLAIN.set(self.0);
        }
    }
    let _restore = Restore(PLAIN.replace(true));
    f()
}

fn over_wallpaper() -> bool {
    !PLAIN.get() && WALLPAPER_WINDOWS.load(Ordering::Relaxed) > 0
}

/// Secondary text: hints, subtitles and timestamps.
pub fn muted_foreground() -> u32 {
    let p = palette();
    if over_wallpaper() { p.wallpaper_muted_foreground } else { p.muted_foreground }
}

pub fn border() -> u32 {
    let p = palette();
    if over_wallpaper() { p.wallpaper_border } else { p.border }
}

/// How a window sits over a wallpaper, from the web UI's `html.has-wallpaper`: the theme's
/// background ink laid over the photo (`scrim`), then the header and canvas at these opacities.
/// The sidebar is not part of it: it stays opaque, as without a wallpaper. The photo left under a surface is `(1 - surface) * (1 - scrim)`; the two multiply
/// and get small fast, so tune the scrim rather than the surfaces.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Backdrop {
    pub scrim: f32,
    pub header: f32,
    pub canvas: f32,
}

impl Backdrop {
    /// The weights for a wallpaper rendered with `look`, one of the add-on's filters. Print keeps
    /// the most local contrast, dots of black beside dots of colour, so it gets the heaviest
    /// scrim; frosted has blurred its detail away, so it may show the most photo.
    pub fn for_look(look: &str) -> Self {
        match look {
            "print" => Self { scrim: 0.58, header: 0.55, canvas: 0.58 },
            "frosted" => Self { scrim: 0.50, header: 0.52, canvas: 0.54 },
            _ => Self { scrim: 0.52, header: 0.55, canvas: 0.58 },
        }
    }
}

/// Fills for the chat side's large surfaces.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Surfaces {
    pub header: Hsla,
    pub canvas: Hsla,
}

impl Surfaces {
    /// `palette`'s opaque surfaces, or see-through ones over a wallpaper's `backdrop`.
    pub fn new(palette: &Palette, backdrop: Option<Backdrop>) -> Self {
        let b = backdrop.unwrap_or(Backdrop { scrim: 0., header: 1., canvas: 1. });
        Self {
            header: alpha(palette.header, b.header),
            canvas: alpha(palette.canvas, b.canvas),
        }
    }
}

// Derived colors: token blends at fixed opacities over a surface.
/// `border-border/60` on the sidebar.
pub fn sidebar_line() -> u32 { mix(border(), sidebar(), 0.6) }
/// `border-border/40` on the sidebar.
pub fn section_line() -> u32 { mix(border(), sidebar(), 0.4) }
/// `border-border/60` on the canvas.
pub fn canvas_line() -> u32 { mix(border(), canvas(), 0.6) }
/// Selected chat row: `bg-sidebar-primary/18`.
pub fn selected_row() -> u32 { mix(primary(), sidebar(), 0.18) }
/// `text-muted-foreground/60` on the sidebar.
pub fn faint() -> u32 { mix(muted_foreground(), sidebar(), 0.6) }
/// The "Zest" label above replies: `text-muted-foreground/80` on the canvas.
pub fn label() -> u32 { mix(muted_foreground(), canvas(), 0.8) }
/// Input and tool-output fill: `bg-input/30` on the canvas.
pub fn input_bg() -> u32 { mix(border(), canvas(), 0.3) }
/// `hover:bg-input/50` on the canvas.
pub fn input_hover() -> u32 { mix(border(), canvas(), 0.5) }
/// Table and artifact outline: `border-border/80` on the canvas.
pub fn soft_border() -> u32 { mix(border(), canvas(), 0.8) }
/// Table body: `bg-card/30` on the canvas.
pub fn table_bg() -> u32 { mix(card(), canvas(), 0.3) }
/// Table header: `bg-secondary/80` on the canvas.
pub fn table_head() -> u32 { mix(secondary(), canvas(), 0.8) }
/// Code language chip: `bg-muted/60` on a card.
pub fn chip_bg() -> u32 { mix(secondary(), card(), 0.6) }
/// Model picker text: `text-foreground/85` on a card.
pub fn model_text() -> u32 { mix(foreground(), card(), 0.85) }
/// Text selection: the primary accent dimmed onto the canvas.
pub fn selection() -> u32 { mix(primary(), canvas(), 0.35) }

// Shared by every theme.
pub const WARNING: u32 = 0xedb200;
/// Text on primary buttons.
pub const ON_PRIMARY: u32 = 0xffffff;

pub const SIDEBAR_WIDTH: f32 = 224.;
pub const CHAT_MAX: f32 = 720.;

pub const MONO: &str = "Consolas";

/// A text face the Appearance tab offers. `family` is the name GPUI resolves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Face {
    pub id: &'static str,
    pub name: &'static str,
    pub family: &'static str,
    /// Bundled with the app, so always available.
    pub bundled: bool,
}

/// The interface fonts on offer. Geist ships with the app; the others are
/// offered when installed on this computer.
pub const FACES: [Face; 6] = [
    Face { id: "geist", name: "Geist", family: "Geist", bundled: true },
    Face { id: "inter", name: "Inter", family: "Inter", bundled: false },
    Face { id: "plus-jakarta", name: "Plus Jakarta Sans", family: "Plus Jakarta Sans", bundled: false },
    Face { id: "jetbrains-mono", name: "JetBrains Mono", family: "JetBrains Mono", bundled: false },
    Face { id: "fira-code", name: "Fira Code", family: "Fira Code", bundled: false },
    Face { id: "system", name: "System UI", family: SYSTEM_UI, bundled: true },
];

#[cfg(target_os = "windows")]
const SYSTEM_UI: &str = "Segoe UI";
#[cfg(target_os = "macos")]
const SYSTEM_UI: &str = ".SystemUIFont";
#[cfg(not(any(target_os = "windows", target_os = "macos")))]
const SYSTEM_UI: &str = "sans-serif";

static ACTIVE_FACE: AtomicUsize = AtomicUsize::new(0);

pub fn face() -> &'static Face {
    &FACES[ACTIVE_FACE.load(Ordering::Relaxed).min(FACES.len() - 1)]
}

/// The interface font family.
pub fn sans() -> &'static str {
    face().family
}

/// Switches the interface font; an unknown id falls back to Geist.
pub fn set_face(id: &str) -> &'static Face {
    let index = FACES.iter().position(|f| f.id == id).unwrap_or(0);
    ACTIVE_FACE.store(index, Ordering::Relaxed);
    &FACES[index]
}

/// Faces usable on this computer: bundled ones plus installed families.
pub fn available_faces(cx: &App) -> Vec<&'static Face> {
    let installed = cx.text_system().all_font_names();
    FACES.iter().filter(|f| f.bundled || installed.iter().any(|n| n == f.family)).collect()
}

static BLOCK_STREAMING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static COMPACT_SIDEBAR: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Customize > Chat view > "Stream complete blocks" (default off): a streaming reply shows only
/// its complete Markdown blocks instead of streaming token by token.
pub fn block_streaming() -> bool {
    BLOCK_STREAMING.load(Ordering::Relaxed)
}

pub fn set_block_streaming(on: bool) {
    BLOCK_STREAMING.store(on, Ordering::Relaxed);
}

/// Customize > Chat view > Chat history: the compact one-line list instead of the project tree.
pub fn compact_sidebar() -> bool {
    COMPACT_SIDEBAR.load(Ordering::Relaxed)
}

pub fn set_compact_sidebar(on: bool) {
    COMPACT_SIDEBAR.store(on, Ordering::Relaxed);
}

/// The saved look and chat-view choices, per machine.
#[derive(Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Appearance {
    #[serde(default)]
    pub theme: String,
    #[serde(default)]
    pub font: String,
    /// "project" (default) or "compact", as `zest.chatViewMode`.
    #[serde(default)]
    pub chat_view: String,
    #[serde(default)]
    pub block_streaming: bool,
}

fn appearance_path() -> Option<std::path::PathBuf> {
    dirs::config_dir().map(|d| d.join("zest").join("gpui-appearance.json"))
}

/// Applies the saved theme and font, falling back to the defaults when the file is missing or unreadable.
pub fn load_appearance() {
    let saved = appearance_path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|body| serde_json::from_str::<Appearance>(&body).ok())
        .unwrap_or_default();
    set_theme(&saved.theme);
    set_face(&saved.font);
    set_compact_sidebar(saved.chat_view == "compact");
    set_block_streaming(saved.block_streaming);
}

/// Saves the active theme and font for the next launch.
pub fn save_appearance() -> Result<(), String> {
    let path = appearance_path().ok_or("This system has no configuration folder.")?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let value = Appearance {
        theme: palette().id.into(),
        font: face().id.into(),
        chat_view: if compact_sidebar() { "compact" } else { "project" }.into(),
        block_streaming: block_streaming(),
    };
    zest_core::fsutil::atomic_write_json(&path, &value).map_err(|e| format!("Could not save appearance: {e}"))
}

/// `color` at `alpha` opacity, like Tailwind's `bg-foreground/5`.
pub fn alpha(color: u32, alpha: f32) -> Hsla {
    let mut c: Hsla = rgb(color).into();
    c.a = alpha;
    c
}

/// A Lucide icon, muted unless recolored with `.text_color()`. SVGs do not inherit their
/// parent's text color.
pub fn icon(icon: Icon, size: f32) -> Svg {
    svg()
        .path(icon.path())
        .size(px(size))
        .flex_none()
        .text_color(rgb(muted_foreground()))
}

/// Smoothly rotates an SVG icon while mounted; stops automatically when unmounted and
/// respects `App::reduce_motion`.
pub fn spin_icon(
    id: impl Into<ElementId>,
    glyph: Icon,
    size: f32,
    color: u32,
) -> AnimationElement<Svg> {
    icon(glyph, size)
        .text_color(rgb(color))
        .with_animation(
            id,
            Animation::new(std::time::Duration::from_millis(850)).repeat_synced(),
            |svg, delta| {
                svg.with_transformation(Transformation::rotate(radians(
                    delta * std::f32::consts::TAU,
                )))
            },
        )
}

/// A smoothly spinning `LoaderCircle` in the active theme's primary color.
pub fn spinner(id: impl Into<ElementId>, size: f32) -> AnimationElement<Svg> {
    spinner_colored(id, size, primary())
}

/// A smoothly spinning `LoaderCircle` in a chosen theme color token.
pub fn spinner_colored(
    id: impl Into<ElementId>,
    size: f32,
    color: u32,
) -> AnimationElement<Svg> {
    spin_icon(id, Icon::LoaderCircle, size, color)
}

/// The bundled Zest mark used on onboarding/auth screens (`BrandMark`).
pub fn zest_mark(size: f32) -> Img {
    img("brand/zest-mark.png").size(px(size)).flex_none()
}

/// Compact pulsing Zest mark rendered beside the streaming cursor (`ZestPulse`).
pub fn zest_pulse(id: impl Into<ElementId>, size: f32) -> AnimationElement<Div> {
    div()
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .child(zest_mark(size))
        .with_animation(
            id,
            Animation::new(std::time::Duration::from_millis(1600))
                .repeat_synced()
                .with_easing(pulsating_between(0.4, 1.0)),
            |d, alpha| d.opacity(alpha),
        )
}

/// Three staggered bouncing dots matching the pre-GPUI `WorkingDots` indicator.
pub fn working_dots(id: impl Into<ElementId>) -> AnimationElement<Div> {
    let dot_color = alpha(foreground(), 0.7);
    div()
        .flex_none()
        .h(px(12.))
        .pb(px(1.))
        .flex()
        .flex_row()
        .items_end()
        .gap(px(2.))
        .with_animation(
            id,
            Animation::new(std::time::Duration::from_millis(900)).repeat_synced(),
            move |d, delta| {
                // Offsets start all three dots level at `delta = 0` (also the reduced-motion pose)
                // and sweep a smooth left-to-right bounce wave across the loop.
                const OFFSETS: [f32; 3] = [0.0, -0.18, -0.36];
                const WINDOW: f32 = 0.55;
                let mut row = d;
                for offset in OFFSETS {
                    let phase = (delta + offset).rem_euclid(1.0);
                    let lift = if phase < WINDOW {
                        (phase / WINDOW * std::f32::consts::PI).sin() * 4.0
                    } else {
                        0.0
                    };
                    row = row.child(
                        div()
                            .size(px(6.))
                            .rounded_full()
                            .bg(dot_color)
                            .mb(px(lift)),
                    );
                }
                row
            },
        )
}

/// Computes per-character highlight runs for a left-to-right text shimmer sweep.
pub fn shimmer_highlights(
    text: &str,
    delta: f32,
    base: u32,
    highlight: u32,
) -> Vec<(std::ops::Range<usize>, HighlightStyle)> {
    let char_bounds: Vec<(usize, usize)> = text
        .char_indices()
        .map(|(start, ch)| (start, start + ch.len_utf8()))
        .collect();
    let count = char_bounds.len();
    if count == 0 {
        return Vec::new();
    }
    let spread = (count as f32 * 0.35).clamp(2.5, 6.0);
    let center = -spread + delta.clamp(0.0, 1.0) * (count as f32 + spread * 2.0);
    char_bounds
        .into_iter()
        .enumerate()
        .map(|(i, (start, end))| {
            let dist = ((i as f32) - center).abs() / spread;
            let weight = if dist < 1.0 {
                0.5 * (1.0 + (dist * std::f32::consts::PI).cos())
            } else {
                0.0
            };
            let color = mix(highlight, base, weight);
            (
                start..end,
                HighlightStyle {
                    color: Some(rgb(color).into()),
                    ..Default::default()
                },
            )
        })
        .collect()
}

/// Sweeps a bright theme-colored shimmer highlight left-to-right across `text`
/// (matching pre-GPUI `.shimmer-text` and `TraceLine status="running"`).
pub fn shimmer_text(
    id: impl Into<ElementId>,
    text: impl Into<SharedString>,
    base: u32,
    highlight: u32,
    duration_ms: u64,
) -> AnimationElement<Div> {
    let text = text.into();
    div()
        .min_w_0()
        .text_color(rgb(base))
        .with_animation(
            id,
            Animation::new(std::time::Duration::from_millis(duration_ms)).repeat_synced(),
            move |d, delta| {
                let runs = shimmer_highlights(text.as_ref(), delta, base, highlight);
                d.child(StyledText::new(text.clone()).with_highlights(runs))
            },
        )
}

/// Compact elapsed turn duration matching pre-GPUI `elapsedLabel`: `8s`, `6m 51s`, `1h 04m`.
pub fn elapsed_label(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m {:02}s", secs / 60, secs % 60)
    } else {
        format!("{}h {:02}m", secs / 3600, (secs % 3600) / 60)
    }
}

/// Resolves the official monochrome brand SVG path for a provider id / choice.
pub fn provider_mark_path(
    id: &str,
    choice: Option<zest_core::provider_setup::ProviderChoice>,
) -> Option<&'static str> {
    use zest_core::provider_setup::ProviderChoice;
    let id = id.trim().to_ascii_lowercase();
    if id == "codex" || id.starts_with("codex-") || id.starts_with("openai") {
        return Some("brand/codex.svg");
    }
    if id == "claude" || id.starts_with("claude-") || id.starts_with("anthropic") {
        return Some("brand/claude.svg");
    }
    if id.starts_with("deepseek") {
        return Some("brand/deepseek.svg");
    }
    if id.starts_with("gemini") || id == "antigravity" {
        return Some("brand/gemini.svg");
    }
    match choice {
        Some(ProviderChoice::ClaudeCode | ProviderChoice::Anthropic) => Some("brand/claude.svg"),
        Some(ProviderChoice::CodexCli | ProviderChoice::ChatGpt) => Some("brand/codex.svg"),
        _ => None,
    }
}

/// Renders the original provider brand icon (or a server icon for generic endpoints)
/// using the active theme's foreground color.
/// A provider's mark, chosen by its id or, for an id that names no brand ("work"), its kind.
pub fn provider_icon_for(id: &str, config: Option<&zest_core::ProviderConfig>, size: f32) -> Svg {
    let brand = match config {
        Some(_) if provider_mark_path(id, None).is_some() => id,
        Some(zest_core::ProviderConfig::Anthropic { .. } | zest_core::ProviderConfig::ClaudeCode { .. }) => "claude",
        Some(zest_core::ProviderConfig::CodexCli { .. } | zest_core::ProviderConfig::CodexOAuth { .. }) => "codex",
        _ => id,
    };
    provider_icon(brand, None, size)
}

pub fn provider_icon(
    id: &str,
    choice: Option<zest_core::provider_setup::ProviderChoice>,
    size: f32,
) -> Svg {
    let path = provider_mark_path(id, choice).unwrap_or_else(|| Icon::Server.path());
    svg()
        .path(path)
        .size(px(size))
        .flex_none()
        .text_color(rgb(foreground()))
}

static BRAND_FILES: &[(&str, &[u8])] = &[
    ("brand/zest-mark.png", include_bytes!("../icons/zest-mark.png")),
    ("brand/codex.svg", include_bytes!("../assets/brand/codex.svg")),
    ("brand/claude.svg", include_bytes!("../assets/brand/claude.svg")),
    ("brand/deepseek.svg", include_bytes!("../assets/brand/deepseek.svg")),
    ("brand/gemini.svg", include_bytes!("../assets/brand/gemini.svg")),
];

pub struct Assets;

impl AssetSource for Assets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        if let Some((_, bytes)) = BRAND_FILES.iter().find(|(name, _)| *name == path) {
            return Ok(Some(Cow::Borrowed(*bytes)));
        }
        Ok(crate::icons_generated::FILES
            .iter()
            .find(|(name, _)| *name == path)
            .map(|(_, bytes)| Cow::Borrowed(*bytes)))
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        Ok(crate::icons_generated::FILES
            .iter()
            .chain(BRAND_FILES.iter())
            .filter(|(name, _)| name.starts_with(path))
            .map(|(name, _)| SharedString::from(*name))
            .collect())
    }
}

/// Registers Geist (SIL OFL 1.1, see `assets/fonts/Geist-OFL.txt`), the default face.
pub fn load_fonts(cx: &mut App) {
    let fonts = vec![
        Cow::Borrowed(include_bytes!("../assets/fonts/Geist-Regular.ttf").as_slice()),
        Cow::Borrowed(include_bytes!("../assets/fonts/Geist-Medium.ttf").as_slice()),
        Cow::Borrowed(include_bytes!("../assets/fonts/Geist-SemiBold.ttf").as_slice()),
    ];
    if let Err(error) = cx.text_system().add_fonts(fonts) {
        eprintln!("Could not load the Geist font: {error}");
    }
}

/// Starts the app with Zest's assets and fonts.
pub fn application() -> Application {
    load_appearance();
    gpui_platform::application().with_assets(Assets)
}

#[cfg(test)]
mod tests {
    use super::{Appearance, Assets, Backdrop, Icon, Surfaces, THEMES, mix, set_face, set_theme};
    use gpui::{AssetSource, Hsla, rgb};

    /// WCAG contrast ratio between two opaque colors.
    fn contrast(a: u32, b: u32) -> f32 {
        let luminance = |c: u32| {
            let channel = |shift: u32| {
                let v = ((c >> shift) & 0xff) as f32 / 255.;
                if v <= 0.03928 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) }
            };
            0.2126 * channel(16) + 0.7152 * channel(8) + 0.0722 * channel(0)
        };
        let (a, b) = (luminance(a), luminance(b));
        (a.max(b) + 0.05) / (a.min(b) + 0.05)
    }

    #[::core::prelude::v1::test]
    fn surfaces_stay_opaque_theme_colors_without_a_wallpaper() {
        for palette in &THEMES {
            let opaque = |color: u32| -> Hsla { rgb(color).into() };
            assert_eq!(
                Surfaces::new(palette, None),
                Surfaces {
                    header: opaque(palette.header),
                    canvas: opaque(palette.canvas),
                },
                "{}",
                palette.id
            );
        }
    }

    /// The sidebar stays as it is without a wallpaper: opaque (it has no `Surfaces` fill) and
    /// drawn with the theme's own muted text and lines.
    #[::core::prelude::v1::test]
    fn the_sidebar_keeps_the_theme_colors_while_a_wallpaper_shows() {
        super::wallpaper_shown(true);
        assert!(super::over_wallpaper(), "the chat side lifts its muted text and lines");
        assert!(!super::without_wallpaper(super::over_wallpaper), "the sidebar keeps the theme's own");
        assert!(super::over_wallpaper(), "only what is built inside the call is plain");
        super::wallpaper_shown(false);
    }

    #[::core::prelude::v1::test]
    fn a_wallpaper_shows_through_the_header_and_canvas_and_muted_text_stays_readable() {
        for palette in &THEMES {
            // The photo at its worst for reading: white under a dark theme, black under a light one.
            let photo = if palette.dark { 0xffffff } else { 0x000000 };
            for look in zest_plugin_api::WALLPAPER_FILTERS {
                let backdrop = Backdrop::for_look(look);
                let scrimmed = mix(palette.background, photo, backdrop.scrim);
                let fills = Surfaces::new(palette, Some(backdrop));
                for (surface, color, fill) in [
                    ("header", palette.header, fills.header),
                    ("canvas", palette.canvas, fills.canvas),
                ] {
                    let case = format!("{} {look} {surface}", palette.id);
                    // Below about 15% the photo reads as broken rather than subtle.
                    let photo_left = (1. - fill.a) * (1. - backdrop.scrim);
                    assert!(photo_left >= 0.15, "{case}: only {photo_left:.2} of the photo shows");
                    let behind = mix(color, scrimmed, fill.a);
                    let ratio = contrast(palette.wallpaper_muted_foreground, behind);
                    assert!(ratio >= 4.5, "{case}: muted text contrast {ratio:.2}");
                }
            }
        }
    }

    #[::core::prelude::v1::test]
    fn zest_blends_match_their_reference_colors() {
        let zest = &THEMES[0];
        assert_eq!(mix(zest.border, zest.sidebar, 0.6), 0x202225);
        assert_eq!(mix(zest.border, zest.canvas, 0.6), 0x1f2125);
        assert_eq!(mix(zest.primary, zest.sidebar, 0.18), 0x202336);
        assert_eq!(mix(zest.muted_foreground, zest.canvas, 0.8), 0x71767d);
        assert_eq!(mix(0xffffff, 0x000000, 0.5), 0x808080);
    }

    #[::core::prelude::v1::test]
    fn unknown_theme_and_font_fall_back_to_the_defaults() {
        assert_eq!(set_theme("oceanic").id, "oceanic");
        assert_eq!(set_theme("no-such-theme").id, "zest");
        assert_eq!(set_face("fira-code").id, "fira-code");
        assert_eq!(set_face("").id, "geist");
        let saved: Appearance = serde_json::from_str("{}").unwrap();
        assert_eq!(saved, Appearance::default());
        assert!(!saved.block_streaming, "token-by-token streaming defaults on (block_streaming off)");
        let older: Appearance = serde_json::from_str(r#"{"theme":"nights","font":"inter"}"#).unwrap();
        assert!(!older.block_streaming && older.chat_view.is_empty());
    }

    #[::core::prelude::v1::test]
    fn every_icon_is_bundled_as_svg() {
        for icon in [Icon::SquarePen, Icon::GitPullRequest, Icon::X] {
            let bytes = Assets.load(icon.path()).unwrap().expect("icon is bundled");
            assert!(bytes.starts_with(b"<svg"));
        }
        assert_eq!(Assets.list("icons/").unwrap().len(), crate::icons_generated::FILES.len());
    }

    #[::core::prelude::v1::test]
    fn brand_assets_and_provider_marks_resolve() {
        let logo = Assets.load("brand/zest-mark.png").unwrap().expect("zest mark bundled");
        assert!(logo.starts_with(b"\x89PNG"));
        for (id, expected) in [
            ("codex", "brand/codex.svg"),
            ("codex-chatgpt", "brand/codex.svg"),
            ("openai", "brand/codex.svg"),
            ("claude", "brand/claude.svg"),
            ("anthropic", "brand/claude.svg"),
            ("deepseek-chat", "brand/deepseek.svg"),
            ("gemini", "brand/gemini.svg"),
        ] {
            let path = super::provider_mark_path(id, None).expect("known brand mark");
            assert_eq!(path, expected);
            let svg_bytes = Assets.load(path).unwrap().expect("brand svg bundled");
            assert!(svg_bytes.starts_with(b"<svg"));
        }
        assert_eq!(super::provider_mark_path("local-ollama", None), None);
    }

    #[::core::prelude::v1::test]
    fn shimmer_highlights_sweep_across_utf8_characters() {
        let text = "Thinking…";
        let base = 0x808080;
        let highlight = 0xffffff;
        let start_runs = super::shimmer_highlights(text, 0.0, base, highlight);
        assert_eq!(start_runs.len(), text.chars().count());
        assert_eq!(start_runs.first().unwrap().0.start, 0);
        assert_eq!(start_runs.last().unwrap().0.end, text.len());

        // Mid-sweep brightens middle glyphs above the base tone.
        let mid_runs = super::shimmer_highlights(text, 0.5, base, highlight);
        let mid_color = mid_runs[4].1.color.expect("mid glyph colored");
        let edge_color = start_runs[4].1.color.expect("edge glyph colored");
        assert!(mid_color.l > edge_color.l, "shimmer peak should brighten glyph at sweep center");
    }

    #[::core::prelude::v1::test]
    fn elapsed_label_formats_seconds_minutes_and_hours() {
        assert_eq!(super::elapsed_label(0), "0s");
        assert_eq!(super::elapsed_label(8), "8s");
        assert_eq!(super::elapsed_label(59), "59s");
        assert_eq!(super::elapsed_label(60), "1m 00s");
        assert_eq!(super::elapsed_label(411), "6m 51s");
        assert_eq!(super::elapsed_label(3840), "1h 04m");
    }
}
