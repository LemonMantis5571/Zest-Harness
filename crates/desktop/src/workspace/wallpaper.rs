//! The background image behind the chat side of the window, chosen under
//! Customize > Appearance. `zest_wallpaper` keeps it in Zest's own folder.

use super::*;
use crate::plugins;
use zest_wallpaper::{Store, Wallpaper};

/// What each look is called on the Appearance page, in `zest_wallpaper::LOOKS` order.
const LOOK_NAMES: [(&str, &str); 8] = [
    ("none", "Original"),
    ("print", "Print"),
    ("frosted", "Frosted"),
    ("noir", "Noir"),
    ("sepia", "Sepia"),
    ("warm", "Warm"),
    ("cool", "Cool"),
    ("muted", "Muted"),
];

#[derive(Default)]
pub(super) struct Background {
    current: Option<Wallpaper>,
    pub(super) image: Option<Arc<Image>>,
    busy: bool,
}

enum Action {
    Load,
    Choose(PathBuf),
    Look(&'static str),
    Clear,
}

fn folder() -> Result<PathBuf, String> {
    dirs::data_local_dir()
        .map(|path| path.join("Zest").join("wallpaper"))
        .ok_or_else(|| "Could not find Zest's folder.".to_string())
}

impl Action {
    fn run(self, store: &Store) -> Result<Option<(Wallpaper, Arc<Image>)>, String> {
        let wallpaper = match self {
            Self::Load => {
                // Whoever had the old Wallpaper add-on on keeps their picture.
                if let Some(old) = plugins::old_wallpaper_folder() {
                    store.adopt(&old);
                }
                store.load()?
            }
            Self::Choose(path) => {
                // A new picture keeps the look already chosen.
                let look = store.load().ok().flatten().map_or("none", |w| w.look);
                Some(store.set_image(&path, look)?)
            }
            Self::Look(look) => Some(store.set_look(look)?),
            Self::Clear => {
                store.clear();
                None
            }
        };
        wallpaper
            .map(|wallpaper| image_of(&wallpaper.image).map(|image| (wallpaper, image)))
            .transpose()
    }
}

fn image_of(path: &std::path::Path) -> Result<Arc<Image>, String> {
    let format = match path.extension().and_then(|ext| ext.to_str()) {
        Some("png") => ImageFormat::Png,
        _ => ImageFormat::Jpeg,
    };
    let bytes = std::fs::read(path).map_err(|_| "Could not read the background image.".to_string())?;
    Ok(Arc::new(Image::from_bytes(format, bytes)))
}

impl Background {
    /// Returns whether the window started or stopped showing an image.
    fn set(&mut self, wallpaper: Option<(Wallpaper, Arc<Image>)>) -> bool {
        let had = self.image.is_some();
        (self.current, self.image) = wallpaper.map_or((None, None), |(w, image)| (Some(w), Some(image)));
        let changed = had != self.image.is_some();
        if changed {
            crate::theme::wallpaper_shown(!had);
        }
        changed
    }

    /// How the window sits over its image, or `None` without one.
    pub(super) fn backdrop(&self) -> Option<crate::theme::Backdrop> {
        self.image.as_ref()?;
        let look = self.current.as_ref().map_or("none", |w| w.look);
        Some(crate::theme::Backdrop::for_look(look))
    }
}

impl Drop for Background {
    fn drop(&mut self) {
        if self.image.is_some() {
            crate::theme::wallpaper_shown(false);
        }
    }
}

impl Workspace {
    pub(super) fn load_wallpaper(&mut self, cx: &mut Context<Self>) {
        self.apply_wallpaper(Action::Load, cx);
    }

    /// Fills for the header and canvas: see-through while an image shows.
    pub(super) fn surfaces(&self) -> crate::theme::Surfaces {
        crate::theme::Surfaces::new(crate::theme::palette(), self.wallpaper.backdrop())
    }

    fn apply_wallpaper(&mut self, action: Action, cx: &mut Context<Self>) {
        // The offline demo leaves the image on this PC alone, as it does settings.
        if self.project.demo || self.wallpaper.busy {
            return;
        }
        let store = match folder() {
            Ok(dir) => Store::new(dir),
            Err(error) => return self.toast(ToastKind::Error, error, cx),
        };
        self.wallpaper.busy = true;
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { action.run(&store) })
                .await;
            let _ = this.update(cx, |ws, cx| {
                ws.wallpaper.busy = false;
                let changed = match result {
                    Ok(wallpaper) => ws.wallpaper.set(wallpaper),
                    Err(error) => {
                        ws.toast(ToastKind::Error, error, cx);
                        false
                    }
                };
                // Muted text and lines are lifted app-wide, so every window repaints.
                if changed {
                    cx.refresh_windows();
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn choose_wallpaper(&mut self, cx: &mut Context<Self>) {
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Choose background image".into()),
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = paths.await
                && let Some(path) = paths.into_iter().next()
            {
                let _ = this.update(cx, |ws, cx| ws.apply_wallpaper(Action::Choose(path), cx));
            }
        })
        .detach();
    }

    /// The Background image section of Customize > Appearance.
    pub(super) fn wallpaper_section(&self, cx: &mut Context<Self>) -> AnyElement {
        use crate::theme::{self, Icon};
        use crate::ui::{self, Variant};

        let heading = ui::section_heading(
            "Background image",
            "A picture behind the chat. Zest keeps its own copy, so the original can move.",
        );
        if self.project.demo {
            return div()
                .flex()
                .flex_col()
                .gap_3()
                .child(heading)
                .child(ui::hint("Open a project window to choose a background image."))
                .into_any_element();
        }
        let current = self.wallpaper.current.as_ref();
        let row = div()
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(px(12.5))
                    .text_color(rgb(theme::muted_foreground()))
                    .child(current.map_or_else(|| "No image".to_string(), |w| w.source_name.clone())),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(ui::button(
                        "choose-wallpaper",
                        Variant::Outline,
                        Some(if self.wallpaper.busy { Icon::LoaderCircle } else { Icon::FolderOpen }),
                        "Choose image",
                        cx.listener(|ws, _, _, cx| ws.choose_wallpaper(cx)),
                    ))
                    .when(current.is_some(), |d| {
                        d.child(ui::button(
                            "clear-wallpaper",
                            Variant::Ghost,
                            Some(Icon::Trash2),
                            "Remove",
                            cx.listener(|ws, _, _, cx| ws.apply_wallpaper(Action::Clear, cx)),
                        ))
                    }),
            );
        let looks = current.map(|wallpaper| {
            div().flex().flex_wrap().gap_2().children(LOOK_NAMES.iter().map(|&(look, name)| {
                ui::select_chip(
                    SharedString::from(format!("look-{look}")),
                    name,
                    wallpaper.look == look,
                    cx.listener(move |ws, _, _, cx| ws.apply_wallpaper(Action::Look(look), cx)),
                )
            }))
        });
        div()
            .flex()
            .flex_col()
            .gap_3()
            .child(heading)
            .child(row)
            .children(looks)
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::{Action, Background, Store, LOOK_NAMES};

    #[test]
    fn every_look_has_a_name_in_order() {
        let looks: Vec<_> = LOOK_NAMES.iter().map(|(look, _)| *look).collect();
        assert_eq!(looks, zest_wallpaper::LOOKS);
    }

    #[test]
    fn an_image_makes_the_window_see_through_until_it_is_removed() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("photo.png");
        image::RgbImage::from_pixel(8, 8, image::Rgb([90, 140, 200])).save(&source).unwrap();
        let store = Store::new(root.path().join("wallpaper"));
        let mut background = Background::default();
        assert_eq!(background.backdrop(), None, "no image keeps every surface opaque");

        let chosen = Action::Choose(source).run(&store).unwrap();
        assert!(background.set(chosen));
        assert_eq!(background.backdrop(), Some(crate::theme::Backdrop::for_look("none")));
        let frosted = Action::Look("frosted").run(&store).unwrap();
        assert!(!background.set(frosted), "a new look keeps the window see-through");
        assert_eq!(background.backdrop(), Some(crate::theme::Backdrop::for_look("frosted")));

        assert!(background.set(Action::Clear.run(&store).unwrap()), "Remove takes the image away");
        assert_eq!(background.backdrop(), None);
        assert_eq!(Action::Look("noir").run(&store).err().as_deref(), Some("Choose an image first."));
    }
}
