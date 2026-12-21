//! Instant zero-LLM command matcher, 1:1 port of `freefall/src/freefall/instant.py`.
//!
//! Matches direct, unambiguous commands in English and Spanish (scroll, tabs,
//! zoom, browser nav, clipboard, press key chords, click/double/right-click,
//! type text, open app/url, restore/maximize, and "again" / "a little more")
//! and executes them in ~1–20 ms without calling any model.

use crate::computer::lines::{parse_chord, Command, MouseButton};

/// One instant-command resolution with a short human confirmation string.
#[derive(Clone, Debug, PartialEq)]
pub struct InstantMatch {
    pub commands: Vec<Command>,
    pub reply: String,
    pub repeatable: bool,
}

/// Remembers the last instant command so "again" / "otra vez" / "a little more" replays it.
#[derive(Clone, Debug, Default)]
pub struct InstantMemory {
    pub last: Option<InstantMatch>,
}

/// Try to resolve `raw` as a zero-LLM instant command.
pub fn match_instant(raw: &str, memory: &InstantMemory) -> Option<InstantMatch> {
    let cleaned = raw.trim().trim_end_matches(['.', '!', '?']).trim();
    if cleaned.is_empty() {
        return None;
    }
    let low = cleaned.to_ascii_lowercase();

    // 1. Repeat last instant command ("again", "otra vez", "a little more", "un poco más")
    if matches!(
        low.as_str(),
        "again"
            | "one more"
            | "one more time"
            | "more"
            | "a little more"
            | "keep going"
            | "otra vez"
            | "de nuevo"
            | "más"
            | "mas"
            | "un poco más"
            | "un poco mas"
    ) {
        return memory.last.clone().filter(|m| m.repeatable);
    }

    // 2. Window state: maximize / restore
    if matches!(
        low.as_str(),
        "maximize"
            | "maximise"
            | "maximize window"
            | "maximizar"
            | "maximiza"
            | "maximiza la ventana"
    ) {
        return Some(InstantMatch {
            commands: vec![Command::Maximize],
            reply: "Maximized window.".into(),
            repeatable: false,
        });
    }
    if matches!(
        low.as_str(),
        "restore"
            | "unminimize"
            | "restore window"
            | "restaurar"
            | "restaura"
            | "restaura la ventana"
    ) {
        return Some(InstantMatch {
            commands: vec![Command::Restore],
            reply: "Restored window.".into(),
            repeatable: false,
        });
    }

    // 3. Scrolling (English + Spanish)
    if let Some(m) = match_scroll(&low) {
        return Some(m);
    }

    // 4. Tabs, browser navigation, zoom, clipboard, undo/redo (Windows `control` shortcuts)
    if let Some(m) = match_shortcut_phrase(&low, cleaned) {
        return Some(m);
    }

    // 5. Pointer actions at current cursor
    match low.as_str() {
        "click" | "left click" | "haz clic" | "clic" => {
            return Some(InstantMatch {
                commands: vec![Command::Click {
                    x: None,
                    y: None,
                    button: MouseButton::Left,
                    count: 1,
                }],
                reply: "Clicked.".into(),
                repeatable: true,
            });
        }
        "double click" | "double-click" | "doble clic" => {
            return Some(InstantMatch {
                commands: vec![Command::Double { x: None, y: None }],
                reply: "Double-clicked.".into(),
                repeatable: true,
            });
        }
        "right click" | "right-click" | "clic derecho" => {
            return Some(InstantMatch {
                commands: vec![Command::Click {
                    x: None,
                    y: None,
                    button: MouseButton::Right,
                    count: 1,
                }],
                reply: "Right-clicked.".into(),
                repeatable: true,
            });
        }
        _ => {}
    }

    // 6. Direct `press <chord>` / `presiona <chord>`
    if let Some(rest) = strip_prefix_ci(cleaned, &["press ", "hit ", "presiona ", "pulsa "]) {
        if let Some(keys) = parse_chord(rest, true) {
            return Some(InstantMatch {
                reply: format!("Pressed {}.", keys.join("+")),
                commands: vec![Command::Press { keys }],
                repeatable: true,
            });
        }
    }

    // 7. Direct `type <text>` / `escribe <text>`
    if let Some(rest) = strip_prefix_ci(cleaned, &["type ", "write ", "escribe "]) {
        let text = rest.trim().trim_matches('"').to_string();
        if !text.is_empty() && text.chars().count() <= 2000 {
            return Some(InstantMatch {
                reply: format!("Typed {} chars.", text.chars().count()),
                commands: vec![Command::Type { text }],
                repeatable: false,
            });
        }
    }

    // 8. Direct `open <app or url>` / `abre <app or url>` (only simple 1-3 word app names or URLs,
    //    not multi-step tasks like "open notepad and type hello" which need the planner!)
    if let Some(rest) = strip_prefix_ci(cleaned, &["open ", "launch ", "abre ", "abrir "]) {
        let target = rest.trim().trim_matches('"').trim();
        let low_t = target.to_ascii_lowercase();
        let multi_step = low_t.contains(" and ")
            || low_t.contains(" then ")
            || low_t.contains(" y ")
            || low_t.contains(" luego ")
            || low_t.contains(',');
        let looks_url = low_t.starts_with("http://") || low_t.starts_with("https://");
        let word_count = target.split_whitespace().count();
        if !target.is_empty() && !multi_step && (looks_url || word_count <= 3) {
            return Some(InstantMatch {
                reply: format!("Opened {target}."),
                commands: vec![Command::Open {
                    target: target.to_string(),
                }],
                repeatable: false,
            });
        }
    }

    None
}

fn match_scroll(low: &str) -> Option<InstantMatch> {
    let (dx, dy, label) = match low {
        "scroll down" | "baja" | "desplaza abajo" | "bajar" => (0, 320, "Scrolled down."),
        "scroll down a bit" | "scroll down a little" | "baja un poco" => {
            (0, 160, "Scrolled down a bit.")
        }
        "scroll down a lot" | "scroll way down" | "baja mucho" => (0, 720, "Scrolled down a lot."),
        "scroll up" | "sube" | "desplaza arriba" | "subir" => (0, -320, "Scrolled up."),
        "scroll up a bit" | "scroll up a little" | "sube un poco" => {
            (0, -160, "Scrolled up a bit.")
        }
        "scroll up a lot" | "scroll way up" | "sube mucho" => (0, -720, "Scrolled up a lot."),
        "scroll left" | "desplaza izquierda" => (-320, 0, "Scrolled left."),
        "scroll right" | "desplaza derecha" => (320, 0, "Scrolled right."),
        "page down" | "página abajo" | "pagina abajo" => {
            return Some(InstantMatch {
                commands: vec![Command::Press {
                    keys: vec!["pagedown".into()],
                }],
                reply: "Page down.".into(),
                repeatable: true,
            });
        }
        "page up" | "página arriba" | "pagina arriba" => {
            return Some(InstantMatch {
                commands: vec![Command::Press {
                    keys: vec!["pageup".into()],
                }],
                reply: "Page up.".into(),
                repeatable: true,
            });
        }
        _ => return None,
    };
    Some(InstantMatch {
        commands: vec![Command::Scroll {
            x: None,
            y: None,
            dx,
            dy,
        }],
        reply: label.into(),
        repeatable: true,
    })
}

fn match_shortcut_phrase(low: &str, original: &str) -> Option<InstantMatch> {
    if let Some(query) = strip_prefix_ci(original, &["find ", "buscar "]) {
        let q = query.trim().trim_matches('"');
        if !q.is_empty() && !q.contains('\n') && q.split_whitespace().count() <= 6 {
            return Some(InstantMatch {
                commands: vec![
                    Command::Press {
                        keys: vec!["control".into(), "f".into()],
                    },
                    Command::Type {
                        text: q.to_string(),
                    },
                ],
                reply: format!("Searching for \"{q}\"."),
                repeatable: false,
            });
        }
    }

    let (keys, reply, repeatable): (&[&str], &str, bool) = match low {
        "next tab" | "siguiente pestaña" | "siguiente pestana" => {
            (&["control", "tab"], "Switched to next tab.", true)
        }
        "previous tab" | "prev tab" | "pestaña anterior" | "pestana anterior" => (
            &["control", "shift", "tab"],
            "Switched to previous tab.",
            true,
        ),
        "new tab" | "nueva pestaña" | "nueva pestana" => {
            (&["control", "t"], "Opened new tab.", true)
        }
        "close tab" | "cerrar pestaña" | "cerrar pestana" => {
            (&["control", "w"], "Closed tab.", false)
        }
        "reopen tab" | "reopen closed tab" | "reabrir pestaña" => {
            (&["control", "shift", "t"], "Reopened tab.", false)
        }
        "reload" | "refresh" | "recargar" | "actualizar" => (&["control", "r"], "Reloaded.", true),
        "back" | "go back" | "atrás" | "atras" | "volver" => {
            (&["option", "left"], "Went back.", true)
        }
        "forward" | "go forward" | "adelante" => (&["option", "right"], "Went forward.", true),
        "zoom in" | "acercar" => (&["control", "="], "Zoomed in.", true),
        "zoom out" | "alejar" => (&["control", "-"], "Zoomed out.", true),
        "reset zoom" | "restablecer zoom" => (&["control", "0"], "Reset zoom.", false),
        "undo" | "deshacer" => (&["control", "z"], "Undid last action.", true),
        "redo" | "rehacer" => (&["control", "y"], "Redid action.", true),
        "copy" | "copiar" => (&["control", "c"], "Copied.", false),
        "paste" | "pegar" => (&["control", "v"], "Pasted.", false),
        "select all" | "seleccionar todo" => (&["control", "a"], "Selected all.", false),
        "save" | "guardar" => (&["control", "s"], "Saved.", false),
        _ => return None,
    };

    Some(InstantMatch {
        commands: vec![Command::Press {
            keys: keys.iter().map(|s| (*s).to_string()).collect(),
        }],
        reply: reply.into(),
        repeatable,
    })
}

fn strip_prefix_ci<'a>(text: &'a str, prefixes: &[&str]) -> Option<&'a str> {
    let low = text.to_ascii_lowercase();
    for p in prefixes {
        if low.starts_with(p) {
            return Some(&text[p.len()..]);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_english_and_spanish_instant_commands_and_repeat() {
        let mut mem = InstantMemory::default();
        let m = match_instant("baja un poco.", &mem).unwrap();
        assert!(matches!(m.commands[0], Command::Scroll { dy: 160, .. }));
        mem.last = Some(m.clone());
        assert_eq!(match_instant("otra vez", &mem), Some(m));

        let tab = match_instant("next tab", &mem).unwrap();
        assert_eq!(
            tab.commands[0],
            Command::Press {
                keys: vec!["control".into(), "tab".into()]
            }
        );

        let max = match_instant("maximizar", &mem).unwrap();
        assert_eq!(max.commands[0], Command::Maximize);

        // Multi-step open should fall through to the vision planner!
        assert!(match_instant("open Discord and drag Pornelius to AFK", &mem).is_none());
        assert!(match_instant("open Notepad", &mem).is_some());
    }
}
