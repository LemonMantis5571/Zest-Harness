---
title: Plugins (Now Playing)
summary: Optional out-of-process add-ons, off by default, that show and control music.
paths:
  - crates/desktop/src/workspace/extras.rs
  - docs/PLUGINS.md
  - docs/plugin.schema.json
  - crates/plugin-api/
  - crates/plugins/
  - crates/desktop/src/plugins.rs
  - scripts/install-plugin.mjs
verify:
  - cargo test --locked --release --manifest-path crates/desktop/Cargo.toml -- plugins::
  - cargo test -p zest-now-playing-plugin
---

# Plugins (Now Playing)

`docs/PLUGINS.md` is the contract (manifest, protocol v1, limits, review checklist). This page is the map.

## Behavior
- Official builds ship no plugins. A plugin is a folder `<id>/` with `plugin.json` and one executable under the local data dir (`%LOCALAPPDATA%\Zest\plugins` on Windows). Plugins are listed when a project window opens and again on Customize > Add-ons, its "Refresh add-ons" button, or a toggle; no restart is needed.
- Every plugin is off until the user presses "Turn on". Only the on/off choice is stored (`<OS config dir>/zest/plugins.json`). "Open add-ons folder" creates and opens the plugins folder; Zest never deletes plugin files.
- Only the kind `now-playing` is supported. An invalid manifest, an id that does not match the folder, protocol other than 1, an executable outside the folder, or an unknown kind lists the plugin with a detail such as "Add-on file is not valid." or "This add-on type is not supported.", and it has no Turn on button. The old `wallpaper` kind gets a "Built in" pill instead of "Not ready" and says "Built into Zest now, under Customize > Appearance. You can delete this add-on.": the background image is a setting now ([settings-and-appearance](settings-and-appearance.md)).
- Each request starts a fresh process in the plugin folder with a cleared environment, one JSON request on stdin (at most 32 KiB), one JSON response on stdout (at most 512 KiB), a 3 s limit, and stderr discarded. A failure shows short generic text as the workspace note, not the plugin's raw output.
- The offline demo shows "Local add-ons are available in project windows." and runs no plugins.
- Now Playing (Windows only): while the plugin is on, a music button labelled with the track title (or "Now Playing") appears in the chat header and opens Customize > Add-ons. The tab shows title, artist and status, Previous / Play / pause / Next (a control the plugin marks unsupported is hidden), and Quieter / Louder in 10-point steps when the plugin reports a volume (clamped 0 to 100 by the host). Metadata is polled every 5 s while it is enabled; polling stops when the plugin reports `disabled`.
- While Now Playing is on and a track is playing or paused, each turn gets an `<zest-plugin id="now-playing" trust="untrusted-metadata">` block (title, artist, album; one line each, `<` and `>` replaced, 240 characters max) under `# Enabled local integrations` in the volatile part of the system prompt. It is not saved in the transcript.

## How it works
1. Wire contract: `crates/plugin-api/src/lib.rs` (`PROTOCOL_VERSION`, `PluginManifest`, `PluginRequest` = get/control/setVolume, `NowPlayingView`, `PluginResponse`).
2. Host: `crates/desktop/src/plugins.rs`. `discover_plugins` and `load_plugin` validate manifests and canonical paths, and `invoke` spawns and bounds the process. The entry points the window uses are `list`, `set_enabled`, `ensure_plugin_folder`, `now_playing`, `control` and `set_volume`; `old_wallpaper_folder` tells the background image where the old add-on kept its picture. `Chat::run` (`native.rs`) calls `plugins::agent_context` on a blocking thread once per turn.
3. Window: `workspace/extras.rs`. `Workspace::apply_extra` runs one `Action` (Refresh, Enable, Play, Volume) on the background executor, ignores clicks while one is running, and stores the rows and track in `Extras`. `poll_music` refreshes the track every 5 s. `extras_body` draws the Add-ons tab, and `track_label` feeds the header button in `workspace/chrome.rs`.
4. Sample: `crates/plugins/now-playing/src/main.rs` (Windows media session and endpoint volume; other OSes return "only works on Windows").
5. Install: `npm run plugin:install -- <id>|--all` (`scripts/install-plugin.mjs`) runs `cargo build -p <package> --release`, copies the binary and `plugin.json` (with `executable` rewritten for the OS) into the plugin folder, and skips Now Playing off Windows under `--all`.

## Verify
- `cargo test --locked --release --manifest-path crates/desktop/Cargo.toml -- plugins::` covers manifest checks, path safety, spawn retry, bounded output, the old wallpaper kind, and the untrusted context block. The now-playing crate has its own tests.
- By hand: `'{"action":"get"}' | target/release/zest-now-playing.exe`.

## Pitfalls
- A new plugin kind needs host functions in `plugins.rs`, UI in `extras.rs`, tests, and a protocol review; `supported_kind` is the gate.
- `invoke` clears the child environment and restores only `SystemRoot`, `WINDIR`, `TEMP`, `TMP`, `PATH`, `TMPDIR`, and `LD_LIBRARY_PATH`. Keep that list and `PLUGINS.md` in step.
- Plugin stdout must hold only the response; any logging there makes the response invalid.
- The `zest-plugin-api` crate has no tests of its own.
