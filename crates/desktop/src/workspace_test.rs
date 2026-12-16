use super::*;

fn git(root: &std::path::Path, args: &[&str]) -> String {
    let output = std::process::Command::new("git")
        .args([
            "-c",
            "user.name=Zest Test",
            "-c",
            "user.email=zest@example.invalid",
            "-c",
            "commit.gpgSign=false",
        ])
        .args(args)
        .current_dir(root)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_string()
}

pub(super) fn init_repository(root: &std::path::Path) {
    git(root, &["init", "-q", "-b", "native-test"]);
    std::fs::write(root.join(".gitignore"), ".zest/\n").unwrap();
    git(root, &["add", ".gitignore"]);
    git(root, &["commit", "--no-verify", "-qm", "Initial checkout"]);
}

// Service runners lack an interactive Windows desktop. Exercise the same
// workspace scenario with a GPUI test window and the real Tokio agent.
#[::core::prelude::v1::test]
fn offline_workspace_smoke() {
    use futures::FutureExt;

    let project = tempfile::tempdir().unwrap();
    init_repository(project.path());
    let project_state = Project::open(project.path().to_owned(), true).unwrap();
    let mut app = gpui::TestAppContext::single();
    app.update(composer::bind_keys);
    app.update(review::bind_keys);
    let window = app.open_window(size(px(1150.), px(790.)), |w, cx| {
        Workspace::new(project_state, w, cx)
    });
    let mut cx = app.to_async();
    let mut scenario = std::pin::pin!(check(window, &mut cx));
    let tick = Duration::from_millis(10);
    let deadline = Instant::now() + Duration::from_secs(180);
    while scenario.as_mut().now_or_never().is_none() {
        app.run_until_parked();
        assert!(
            Instant::now() < deadline,
            "native workspace smoke test timed out"
        );
        // Tokio, Git and the delegation subprocess use real time. Advance
        // GPUI's simulated clock at their pace while their results arrive.
        std::thread::sleep(tick);
        app.executor().advance_clock(tick);
    }
    quit_after_bridges_end(&mut app);
}

/// Closes every window, waits for the chats' Bridge tasks to end, then quits.
///
/// Dropping each chat's Bridge ends its Tokio task, which drops the event sender and wakes the
/// window's receiver from a Tokio thread. If that wake lands while `quit` is shutting the app
/// down, GPUI's test scheduler deadlocks (each side waits on a lock the other holds), so the
/// wakes have to arrive while the app still runs. One `run_until_parked` is not enough: the
/// Tokio task ends in real time, and it hung the Linux job in a test that quit right after one.
#[cfg(test)]
fn quit_after_bridges_end(app: &mut gpui::TestAppContext) {
    let tick = Duration::from_millis(10);
    app.update(|cx| {
        for window in cx.windows() {
            let _ = window.update(cx, |_, window, _| window.remove_window());
        }
    });
    let drain = Instant::now() + Duration::from_secs(2);
    while Instant::now() < drain {
        app.run_until_parked();
        std::thread::sleep(tick);
        app.executor().advance_clock(tick);
    }
    app.quit();
}

async fn changes(handle: WindowHandle<Workspace>, cx: &mut AsyncApp) -> String {
    handle
        .update(cx, |ws, w, cx| ws.page(Panel::Changes, w, cx))
        .unwrap();
    for _ in 0..150 {
        let report = handle.update(cx, |ws, _, _| ws.report.clone()).unwrap();
        if !report.contains("Reading Git") {
            return report;
        }
        settle(cx, 50).await;
    }
    panic!("Changes panel timed out");
}

pub(super) async fn check(handle: WindowHandle<Workspace>, cx: &mut AsyncApp) {
    settle(cx, 300).await;
    let (first, root) = handle
        .update(cx, |ws, _, _| {
            (ws.active.clone(), ws.chats[&ws.active].clone())
        })
        .unwrap();
    let composer = root.read_with(cx, |r, _| r.composer.clone());
    for prompt in ["First native turn", "Second native turn"] {
        cx.update_window(handle.into(), |_, w, cx| {
            composer.update(cx, |c, cx| c.replace_text_in_range(None, prompt, w, cx));
            w.dispatch_keystroke(key("enter"), cx);
        })
        .unwrap();
    }
    for _ in 0..150 {
        if root.read_with(cx, |r, _| r.turns_done == 2) {
            break;
        }
        settle(cx, 75).await;
    }
    handle
        .update(cx, |ws, w, cx| {
            let saved = ws.project.store.load(&first).unwrap();
            assert_eq!(
                saved.messages.len(),
                4,
                "two saved turns: {:?}",
                root.read(cx).note
            );
            assert_eq!(saved.agent_messages.len(), 4);
            assert!(saved.pending_inputs.is_empty());
            assert_eq!(saved.checkpoints.len(), 2);
            assert!(
                saved.messages[3]
                    .searchable_text()
                    .contains("3 wire messages")
            );
            ws.split(w, cx);
            assert_eq!(
                ws.layout.as_ref().unwrap().ids(),
                [first.clone(), ws.active.clone()]
            );
            let second = ws.active.clone();
            ws.add_pane(Direction::Down, w, cx);
            let third = ws.active.clone();
            ws.zoom_active(cx);
            assert!(!ws.layout.as_ref().unwrap().visible(&second));
            ws.zoom_active(cx);
            ws.minimize_active(w, cx);
            assert!(!ws.layout.as_ref().unwrap().visible(&third));
            ws.split(w, cx);
            assert!(ws.layout.is_none());
            ws.reopen_group(ws.saved_layouts.len() - 1, w, cx);
            assert_eq!(
                ws.layout.as_ref().unwrap().ids(),
                [first.clone(), second.clone(), third.clone()]
            );
            ws.open(&third, w, cx);
            assert!(ws.layout.as_ref().unwrap().visible(&third));
            ws.close_pane(&third, w, cx);
            assert_eq!(ws.layout.as_ref().unwrap().ids(), [first.clone(), second.clone()]);
            let saved_splits = ws.saved_layouts.len();
            ws.split(w, cx);
            assert_eq!(ws.saved_layouts.len(), saved_splits + 1);
            ws.forget_group(saved_splits, cx);
            assert_eq!(ws.saved_layouts.len(), saved_splits);
            assert!(ws.layout.is_none());
            assert!(ws.chats.contains_key(&second), "removing a split view keeps its chats");
            ws.open(&first, w, cx);
            assert_eq!(ws.active, first);
            ws.fork(Some(&saved.checkpoints[1].id), w, cx);
            assert_ne!(ws.active, first);
            assert_eq!(ws.chat(cx).thread.lock().unwrap().messages.len(), 2);
            for page in [
                Panel::Settings,
                Panel::Search,
                Panel::Usage,
                Panel::Commands,
                Panel::Checkpoints,
                Panel::Jobs,
            ] {
                ws.page(page, w, cx);
                let _ = ws.panel_body(cx);
            }
        })
        .unwrap();
    assert_eq!(changes(handle, cx).await, "Working tree clean.");
    handle
        .update(cx, |ws, w, cx| ws.open(&first, w, cx))
        .unwrap();
    for (prompt, response, count) in [
        ("Demo: write", interaction::Response::Deny, 3),
        ("Demo: write", interaction::Response::Allow, 4),
        (
            "Demo: question",
            interaction::Response::Answer(vec!["Second".into()]),
            5,
        ),
    ] {
        root.update(cx, |r, cx| r.submit_native(prompt, &[], cx));
        for _ in 0..150 {
            if root.read_with(cx, |r, _| !r.cards.is_empty()) {
                break;
            }
            settle(cx, 50).await;
        }
        root.update(cx, |r, cx| {
            let card = r.cards.front().unwrap_or_else(|| {
                panic!(
                    "{prompt} expected a decision, busy={}, queued={}, turns={}, status={}",
                    r.turn_active,
                    r.pending.len(),
                    r.turns_done,
                    r.note
                )
            });
            match &card.request {
                interaction::Request::Approval { preview, .. } => {
                    assert!(preview.contains("demo.txt"))
                }
                interaction::Request::Question { choices, .. } => {
                    assert_eq!(choices, &["First", "Second"])
                }
            }
            r.respond(response, cx);
        });
        for _ in 0..150 {
            if root.read_with(cx, |r, _| r.turns_done == count) {
                break;
            }
            settle(cx, 50).await;
        }
        handle
            .update(cx, |ws, _, cx| {
                assert_eq!(root.read(cx).turns_done, count);
                assert_eq!(ws.project.path.join("demo.txt").is_file(), count >= 4);
            })
            .unwrap();
    }
    let project_path = handle
        .update(cx, |ws, _, _| ws.project.path.clone())
        .unwrap();
    git(&project_path, &["add", "demo.txt"]);
    git(
        &project_path,
        &[
            "commit",
            "--no-verify",
            "-qm",
            "Commit approved native edit",
        ],
    );
    assert!(git(&project_path, &["status", "--porcelain"]).is_empty());
    let committed_report = changes(handle, cx).await;
    assert!(
        committed_report.contains("+Approved in GPUI"),
        "{committed_report}"
    );
    // Rejecting a hunk in Changes and reverting takes exactly that edit back out.
    let ignore = project_path.join(".gitignore");
    let baseline = std::fs::read_to_string(&ignore).unwrap();
    std::fs::write(&ignore, format!("{baseline}review-scratch/\n")).unwrap();
    assert!(changes(handle, cx).await.contains("+review-scratch/"));
    let ignore_hunk = handle
        .update(cx, |ws, w, cx| {
            // "All changed files": the review, its counts and the revert cover both files.
            ws.changes.selected_file = None;
            let review = &mut ws.changes.review;
            assert_eq!(review.tally(None), (0, 0, 2), "demo.txt and .gitignore");
            assert_eq!(review.tally(Some(".gitignore")), (0, 0, 1));
            let ids = review.hunk_ids(".gitignore");
            review.set(&ids[0], None, None);
            w.focus(&ws.changes.review_focus, cx);
            cx.notify();
            ids[0].clone()
        })
        .unwrap();
    // Draw the review so its key context is on the focus path, then decide by keyboard.
    settle(cx, 50).await;
    cx.update_window(handle.into(), |_, w, cx| w.dispatch_keystroke(key("r"), cx))
        .unwrap();
    assert_eq!(
        handle
            .update(cx, |ws, _, _| ws.changes.review.rejected_by_file(None))
            .unwrap(),
        vec![(".gitignore".to_string(), vec![ignore_hunk])]
    );
    cx.update_window(handle.into(), |_, w, cx| w.dispatch_keystroke(key("enter"), cx))
        .unwrap();
    for _ in 0..150 {
        let idle = handle
            .update(cx, |ws, _, _| ws.changes.busy_action.is_none())
            .unwrap();
        if idle {
            break;
        }
        settle(cx, 50).await;
    }
    assert_eq!(std::fs::read_to_string(&ignore).unwrap(), baseline);
    assert_eq!(changes(handle, cx).await, committed_report);
    assert!(handle
        .update(cx, |ws, _, _| ws.changes.review.rejected_by_file(None).is_empty())
        .unwrap());
    // A split opened after the commit has its own baseline, independent of the first chat.
    handle
        .update(cx, |ws, w, cx| {
            if ws.layout.is_some() {
                ws.split(w, cx);
            }
            ws.split(w, cx);
        })
        .unwrap();
    assert_eq!(changes(handle, cx).await, "Working tree clean.");
    handle
        .update(cx, |ws, w, cx| {
            let saved = ws.project.store.load(&first).unwrap();
            assert!(
                serde_json::to_string(&saved.agent_messages)
                    .unwrap()
                    .contains("Second")
            );
            ws.chats.remove(&first);
            ws.open(&first, w, cx);
            assert_eq!(
                ws.chat(cx).thread.lock().unwrap().agent_messages.len(),
                saved.agent_messages.len()
            );
        })
        .unwrap();
    assert_eq!(changes(handle, cx).await, committed_report);
    handle
        .update(cx, |ws, w, cx| {
            ws.open(&first, w, cx);
            let view = ws.chats[&first].clone();
            let attachment = attachments::prepare_paths(&[ws.project.path.join("demo.txt")])
                .pop()
                .unwrap();
            assert_eq!(attachment.status, "done");
            view.update(cx, |r, cx| {
                r.files.push(native::prepared(attachment));
                r.submit_native("Read attachment", &[], cx);
            });
        })
        .unwrap();
    let reopened = handle
        .update(cx, |ws, _, _| ws.chats[&first].clone())
        .unwrap();
    for _ in 0..150 {
        if reopened.read_with(cx, |r, _| r.turns_done == 1) {
            break;
        }
        settle(cx, 50).await;
    }
    let n = reopened.update(cx, |r, cx| {
        let chat = r.native.clone().unwrap();
        let t = chat.project.store.load(&first).unwrap();
        let input = &t.agent_messages[t.agent_messages.len() - 2];
        assert!(
            serde_json::to_string(input)
                .unwrap()
                .contains("Approved in GPUI")
        );
        r.submit_native("/btw side question", &[], cx);
        t.messages.len()
    });
    for _ in 0..150 {
        if reopened.read_with(cx, |r, _| r.side.finished_answer()) {
            break;
        }
        settle(cx, 50).await;
    }
    reopened.update(cx, |r, cx| {
        assert!(r.side.finished_answer());
        assert_eq!(
            r.native
                .as_ref()
                .unwrap()
                .project
                .store
                .load(&first)
                .unwrap()
                .messages
                .len(),
            n
        );
        r.close_side(cx);
    });
    handle
        .update(cx, |ws, w, cx| ws.page(Panel::Files, w, cx))
        .unwrap();
    for _ in 0..100 {
        if handle
            .update(cx, |ws, _, _| {
                ws.entries.iter().any(|e| e.path == "demo.txt")
            })
            .unwrap()
        {
            break;
        }
        settle(cx, 50).await;
    }
    handle
        .update(cx, |ws, _, cx| {
            assert!(ws.entries.iter().any(|e| e.path == "demo.txt"));
            ws.browse("demo.txt".into(), false, cx);
        })
        .unwrap();
    for _ in 0..100 {
        if handle.update(cx, |ws, _, _| ws.preview.is_some()).unwrap() {
            break;
        }
        settle(cx, 50).await;
    }
    handle
        .update(cx, |ws, w, cx| {
            assert!(
                ws.preview
                    .as_ref()
                    .unwrap()
                    .content
                    .contains("Approved in GPUI")
            );
            // The Workbench beside the chat: a full page moves there with its
            // tool, the preview survives the move, and the toggle closes it.
            ws.toggle_dock(w, cx);
            assert_eq!((ws.panel, ws.dock), (Panel::Chat, Some(Panel::Files)));
            assert!(ws.preview.is_some(), "moving the page beside the chat keeps its file");
            assert!(ws.shows(Panel::Files) && !ws.shows(Panel::Jobs));
            ws.open_dock(Panel::Jobs, w, cx);
            assert_eq!(ws.dock, Some(Panel::Jobs));
            let _ = ws.panel_body_for(Panel::Jobs, "dock-body", cx);
            ws.page(Panel::Settings, w, cx);
            assert!(!ws.shows(Panel::Jobs), "a page hides the panel");
            ws.page(Panel::Chat, w, cx);
            assert_eq!(ws.dock, Some(Panel::Jobs), "and it is back with the chat");
            ws.toggle_dock(w, cx);
            assert_eq!(ws.dock, None);
            ws.toggle_dock(w, cx);
            assert_eq!(ws.dock, Some(Panel::Jobs), "the toggle reopens the last tool");
            ws.close_dock(cx);
            ws.page(Panel::Search, w, cx);
            ws.filter.update(cx, |f, cx| {
                f.replace_text_in_range(None, "Second native turn", w, cx)
            });
        })
        .unwrap();
    for _ in 0..100 {
        if handle.update(cx, |ws, _, _| !ws.hits.is_empty()).unwrap() {
            break;
        }
        settle(cx, 50).await;
    }
    handle
        .update(cx, |ws, w, cx| {
            let hit = ws.hits.iter().find(|h| h.thread == first).unwrap().clone();
            ws.open_hit(&hit, w, cx);
        })
        .unwrap();
    let wire_len = reopened.update(cx, |r, cx| {
        let n = r
            .native
            .as_ref()
            .unwrap()
            .thread
            .lock()
            .unwrap()
            .agent_messages
            .len();
        r.submit_native("Demo: write", &[], cx);
        n
    });
    for _ in 0..100 {
        if reopened.read_with(cx, |r, _| !r.cards.is_empty()) {
            break;
        }
        settle(cx, 50).await;
    }
    reopened.update(cx, |r, cx| {
        assert!(!r.cards.is_empty());
        r.submit_native("Pending after stop", &[], cx);
        r.stop(cx);
    });
    for _ in 0..100 {
        if reopened.read_with(cx, |r, _| !r.turn_active) {
            break;
        }
        settle(cx, 50).await;
    }
    // A stopped turn keeps what it committed, closed with an interruption note, so the next
    // turn knows a tool may already have run.
    let stopped_len = handle
        .update(cx, |ws, _, _| {
            let t = ws.project.store.load(&first).unwrap();
            assert!(t.agent_messages.len() > wire_len, "the stopped turn is in the wire history");
            let last = serde_json::to_string(t.agent_messages.last().unwrap()).unwrap();
            assert!(last.contains("this turn was interrupted"), "{last}");
            t.agent_messages.len()
        })
        .unwrap();
    let restored = handle
        .update(cx, |ws, w, cx| {
            let t = ws.project.store.load(&first).unwrap();
            assert_eq!(t.pending_inputs.len(), 1);
            let runs = zest_core::ChatPersistence::open(&ws.project.path)
                .unwrap()
                .runs
                .list_by_thread(&first)
                .unwrap();
            assert!(
                runs.iter()
                    .any(|r| r.status == zest_core::RunStatus::Aborted)
            );
            assert!(
                runs.iter()
                    .any(|r| r.status == zest_core::RunStatus::Completed)
            );
            ws.new_chat(w, cx);
            ws.chats.remove(&first);
            ws.open(&first, w, cx);
            ws.chats[&first].clone()
        })
        .unwrap();
    handle
        .update(cx, |_, w, cx| {
            restored.update(cx, |r, cx| {
                assert!(!r.turn_active);
                let key = r.pending[0].saved_id.clone().unwrap();
                r.edit_queued(&key, w, cx);
                r.queue_input.update(cx, |c, cx| {
                    c.replace_text_in_range(None, "Edited after restart", w, cx);
                });
            });
        })
        .unwrap();
    settle(cx, 75).await;
    handle
        .update(cx, |_, w, cx| {
            w.dispatch_keystroke(key("enter"), cx);
        })
        .unwrap();
    settle(cx, 75).await;
    restored.update(cx, |r, cx| {
        assert_eq!(&r.pending[0].text, "Edited after restart");
        r.start_next();
        cx.notify();
    });
    for _ in 0..150 {
        if restored.read_with(cx, |r, _| r.turns_done == 1) {
            break;
        }
        settle(cx, 50).await;
    }
    restored.read_with(cx, |r, _| {
        let chat = r.native.as_ref().unwrap();
        let t = chat.project.store.load(&first).unwrap();
        assert!(t.pending_inputs.is_empty());
        assert_eq!(t.agent_messages.len(), stopped_len + 2);
        assert_eq!(
            t.messages[t.messages.len() - 2].searchable_text(),
            "Edited after restart"
        );
    });
    model_picker_check(handle, cx).await;
    println!(
        "SELFTEST native_workspace: PASS chat, queue edit and resume after reopen, run records, wire context, checkpoint fork, split, model picker, committed changes after reopen, deny/allow, question, file attachment, file preview, transcript search, side chat isolation and workbench"
    );
    board::selftest::check(handle, cx).await;
    cx.update(|cx| cx.quit());
}

/// The model picker: `/model` opens it with the search field focused, typing narrows it across
/// providers, Enter picks the highlighted model (staying open for its effort), a running turn
/// refuses a pick, and Escape closes it. Then Enter in the command palette runs what its search
/// found.
async fn model_picker_check(handle: WindowHandle<Workspace>, cx: &mut AsyncApp) {
    let root = handle
        .update(cx, |ws, w, cx| {
            ws.new_chat(w, cx);
            for id in ["anthropic", "anthropic-work"] {
                ws.project.config.providers.insert(
                    id.into(),
                    zest_core::ProviderConfig::Anthropic {
                        api_key_env: "ZEST_SELFTEST_NO_KEY".into(),
                        model: None,
                        credential: None,
                    },
                );
            }
            ws.chats[&ws.active].clone()
        })
        .unwrap();
    root.update(cx, |r, cx| r.submit_native("/model", &[], cx));
    settle(cx, 50).await;
    handle
        .update(cx, |ws, w, cx| {
            assert!(matches!(ws.popover, Some(ComposerPopover::Model(None))));
            assert!(ws.model_picker.input.read(cx).focus.is_focused(w));
            assert_eq!(ws.model_rows(cx).len(), 2 * zest_core::provider::ANTHROPIC_KNOWN_MODELS.len());
            let _ = ws.render_model_popover(cx);
            let input = ws.model_picker.input.clone();
            input.update(cx, |c, cx| c.replace_text_in_range(None, "work haiku", w, cx));
        })
        .unwrap();
    settle(cx, 50).await;
    handle
        .update(cx, |ws, _, cx| {
            assert_eq!(ws.model_rows(cx).len(), 1);
        })
        .unwrap();
    handle
        .update(cx, |_, w, cx| w.dispatch_keystroke(key("enter"), cx))
        .unwrap();
    settle(cx, 50).await;
    handle
        .update(cx, |ws, w, cx| {
            let picked = ws.chat(cx).options.lock().unwrap().clone();
            assert_eq!(picked.provider, "anthropic-work");
            assert_eq!(picked.model.as_deref(), Some("claude-haiku-5-5"));
            assert!(
                matches!(ws.popover, Some(ComposerPopover::Model(_))),
                "a model with efforts keeps the picker open"
            );
            assert!(ws.model_picker.input.read(cx).text.is_empty(), "the search clears for the effort step");
            let _ = ws.render_model_popover(cx);
            ws.select_model("anthropic-work", Some("claude-haiku-5-5".into()), Some("high".into()), w, cx);
            ws.chats[&ws.active].update(cx, |r, _| r.turn_active = true);
            ws.pick_model("anthropic".into(), "claude-opus-5-5".into(), w, cx);
            assert_eq!(ws.chat(cx).options.lock().unwrap().provider, "anthropic-work", "a running turn refuses a pick");
            ws.chats[&ws.active].update(cx, |r, _| r.turn_active = false);
            ws.pick_model("anthropic-work".into(), "claude-haiku-5-5".into(), w, cx);
            assert_eq!(
                ws.chat(cx).options.lock().unwrap().effort.as_deref(),
                Some("high"),
                "picking the current model again keeps its effort"
            );
        })
        .unwrap();
    handle
        .update(cx, |_, w, cx| w.dispatch_keystroke(key("escape"), cx))
        .unwrap();
    settle(cx, 50).await;
    handle
        .update(cx, |ws, w, cx| {
            assert!(ws.popover.is_none(), "Escape closes the picker");
            assert!(ws.chats[&ws.active].read(cx).composer.read(cx).focus.is_focused(w));
            ws.project.config.providers.remove("anthropic");
            ws.project.config.providers.remove("anthropic-work");
            // The palette's field keeps its text on Enter, so Enter runs the filtered selection.
            ws.toggle_palette(w, cx);
            let input = ws.palette.as_ref().unwrap().input.clone();
            input.update(cx, |c, cx| c.replace_text_in_range(None, "appearance", w, cx));
        })
        .unwrap();
    settle(cx, 50).await;
    handle
        .update(cx, |_, w, cx| w.dispatch_keystroke(key("enter"), cx))
        .unwrap();
    settle(cx, 50).await;
    handle
        .update(cx, |ws, w, cx| {
            assert!(ws.palette.is_none());
            assert_eq!(ws.panel, Panel::Appearance, "Enter runs the item the search found");
            ws.page(Panel::Chat, w, cx);
        })
        .unwrap();
}

#[cfg(test)]
#[::core::prelude::v1::test]
fn attention_route_follows_window_and_chat_visibility() {
    assert_eq!(chat_alert_route(true, true), AlertRoute::Quiet);
    assert_eq!(chat_alert_route(true, false), AlertRoute::Banner);
    assert_eq!(chat_alert_route(false, true), AlertRoute::System);
    assert_eq!(chat_alert_route(false, false), AlertRoute::System);
}

#[cfg(test)]
#[::core::prelude::v1::test]
fn deleting_active_chat_opens_next_without_panicking() {
    let project_dir = tempfile::tempdir().unwrap();
    let project_state = Project::open(project_dir.path().to_owned(), true).unwrap();
    let mut first = Thread::new();
    first.set_title("First chat").unwrap();
    first.updated_at = 100;
    let first_id = first.id.clone();
    project_state.store.save(&first).unwrap();

    let mut second = Thread::new();
    second.set_title("Second chat").unwrap();
    second.updated_at = 200;
    let second_id = second.id.clone();
    project_state.store.save(&second).unwrap();

    let mut app = gpui::TestAppContext::single();
    app.update(composer::bind_keys);
    let window = app.open_window(size(px(1000.), px(700.)), |w, cx| {
        Workspace::new(project_state, w, cx)
    });
    app.run_until_parked();

    window
        .update(&mut app, |ws, w, cx| {
            ws.open(&second_id, w, cx);
            assert_eq!(ws.active, second_id);
            ws.delete_chat(&second_id, w, cx);
            assert_eq!(ws.active, first_id);
            assert!(ws.chats.contains_key(&ws.active));
            assert!(!ws.chats.contains_key(&second_id));
            assert!(!ws.history.iter().any(|row| row.id == second_id));
        })
        .unwrap();

    quit_after_bridges_end(&mut app);
}

#[cfg(test)]
#[::core::prelude::v1::test]
fn sidebar_row_pins_and_deletes_a_chat_that_is_not_open() {
    let project_dir = tempfile::tempdir().unwrap();
    let project_state = Project::open(project_dir.path().to_owned(), true).unwrap();
    let store = project_state.store.clone();
    let mut closed = Thread::new();
    closed.set_title("Closed chat").unwrap();
    closed.updated_at = 100;
    let closed_id = closed.id.clone();
    store.save(&closed).unwrap();
    let mut open = Thread::new();
    open.set_title("Open chat").unwrap();
    open.updated_at = 200;
    let open_id = open.id.clone();
    store.save(&open).unwrap();

    let mut app = gpui::TestAppContext::single();
    app.update(composer::bind_keys);
    app.update(|cx| cx.bind_keys([KeyBinding::new("escape", ClosePanel, Some("Workspace"))]));
    let window = app.open_window(size(px(1000.), px(700.)), |w, cx| {
        Workspace::new(project_state, w, cx)
    });
    app.run_until_parked();

    window
        .update(&mut app, |ws, w, cx| {
            ws.open(&open_id, w, cx);
            assert!(ws.history.iter().any(|row| row.id == closed_id));

            // Pin changes the closed chat's file and moves its row first.
            ws.set_chat_pinned(&closed_id, true, cx);
            assert!(store.load(&closed_id).unwrap().pinned);
            assert_eq!(ws.history[0].id, closed_id);
            assert!(ws.history[0].pinned);
            assert!(!ws.chats.contains_key(&closed_id), "pinning does not open the chat");

            // A chat whose turn runs is refused before the dialog.
            ws.chats[&open_id].update(cx, |r, _| r.turn_active = true);
            ws.ask_delete_chat(&open_id, w, cx);
            assert!(ws.row_delete.is_none());
            ws.chats[&open_id].update(cx, |r, _| r.turn_active = false);

            // Delete asks first and deletes nothing yet.
            ws.ask_delete_chat(&closed_id, w, cx);
            assert_eq!(ws.row_delete.as_deref(), Some(closed_id.as_str()));
            assert!(ws.delete_chat_dialog(cx).is_some());
            assert!(store.exists(&closed_id));
        })
        .unwrap();
    app.run_until_parked();
    app.simulate_keystrokes(window.into(), "escape");
    app.run_until_parked();

    window
        .update(&mut app, |ws, w, cx| {
            assert!(ws.row_delete.is_none(), "Escape cancels the dialog");
            assert!(store.exists(&closed_id));
            assert_eq!(ws.panel, Panel::Chat);

            // The dialog's Delete runs the header's delete for that row's chat.
            ws.ask_delete_chat(&closed_id, w, cx);
            ws.delete_chat(&closed_id, w, cx);
            assert!(ws.row_delete.is_none());
            assert!(!store.exists(&closed_id), "the saved file is gone");
            assert!(!ws.history.iter().any(|row| row.id == closed_id));
            assert_eq!(ws.active, open_id, "the open chat stays open");
        })
        .unwrap();

    quit_after_bridges_end(&mut app);
}
