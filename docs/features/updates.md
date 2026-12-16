---
title: Updates
summary: Zest finds a newer GitHub release, downloads the installer that matches how it was installed, checks its SHA256, and updates itself.
paths:
  - crates/desktop/src/updater.rs
  - crates/desktop/src/workspace/updates.rs
verify:
  - cargo test --locked --release --manifest-path crates/desktop/Cargo.toml -- updater updates::
  - cargo test --locked --release --manifest-path crates/desktop/Cargo.toml -- --ignored updater::
---

# Updates

## Behavior
- A project window asks GitHub's public releases API for the latest release when it opens and every 12 hours while it stays open. It is one anonymous request: no identifiers, no usage data. A failed check stays quiet and tries again later. The offline demo never checks.
- When the latest release is newer than this build (`0.7.0` is newer than `0.6.0` and than `0.7.0-rc.1`; drafts and pre-releases are never offered), a row above the account button says "Zest 0.7.0 is out".
- How Zest updates depends on how it was installed:
  - The per-user setup (`Zest_<version>_x64-setup.exe`, which leaves `uninstall.exe` beside Zest): "Update" downloads the new setup, runs it silently, and quits. The setup waits until the old program can be replaced, installs, and starts Zest again. No permission prompt.
  - The per-machine MSI (Zest under Program Files): "Update" downloads the new MSI and starts it with Windows' own progress window, which asks for permission; Zest quits and is opened again by hand.
  - Anything else (a development build, the Linux packages): "Download" opens the release page.
- The installer is downloaded into the temp folder and runs only if its SHA256 matches the release's `SHA256SUMS-windows.txt`; otherwise it is deleted and the row says why in a toast. Only URLs under the project's GitHub releases are downloaded or opened.
- While a chat in any Zest window is mid-turn, "Update" refuses with "Let the running chat finish, then update.", because the update quits every window.
- A copy of Zest from before this feature updates by hand once; every release after that updates from the row.

## How it works
1. `updater::check` (`crates/desktop/src/updater.rs`) gets `releases/latest`, and `plan` keeps it only if `newer(CURRENT, tag)`. `install_kind` looks at `current_exe`: `uninstall.exe` beside it means `Install::Setup`, a path under `%ProgramFiles%` means `Install::Msi`, anything else `Install::Other`. `plan` picks that install's asset and `SHA256SUMS-windows.txt`, both under `RELEASES`; a missing asset turns the update into `Install::Other`.
2. `updater::download` reads the sums (64 KiB at most), finds the installer's line with `checksum`, streams the installer (400 MiB at most) into `<temp>/zest-update-<version>/` while hashing it, and compares the SHA256.
3. `updater::run` starts the setup with `/S /relaunch`, or `msiexec.exe /i <msi> /passive` from `%SystemRoot%\System32`, with no handles to Zest.
4. `workspace/updates.rs`: `watch_updates` runs the check on `native::executor()` from `Workspace::new` and keeps the loop in `update_watch`, so it ends with the window. `UpdateState::found` never replaces `Installing`. `install_update` checks `any_turn_running` across the windows whose root is a `Workspace`, then downloads, runs and calls `cx.quit()`; an error puts the row back and shows a toast. `update_row` is drawn in the sidebar between the chat list and the footer (`workspace/chrome.rs`).
5. The setup (`packaging/gpui/windows/installer.nsi`): `WaitForZest` retries opening `zest-desktop.exe` for writing for up to 20 s before `File` replaces it, and `.onInstSuccess` runs `zest-desktop.exe --launcher` when the command line has `/relaunch`.

## Verify
- `cargo test --locked --release --manifest-path crates/desktop/Cargo.toml -- updater updates::` covers version order, the asset each install gets, refusing URLs outside the project's releases, the sums format, the install kinds, and that a check never interrupts an install.
- `-- --ignored updater::` downloads the latest release's setup and checks it against its sums (needs the network).
- The setup itself: build it with `npm run gpui:package`, install the previous release, then let that copy update. Running a setup on a computer replaces its Zest install and Start menu entry.

## Pitfalls
- The asset names in `plan` (`Zest_<version>_x64-setup.exe`, `Zest_<version>_x64_en-US.msi`, `SHA256SUMS-windows.txt`) must match what `scripts/package-gpui.mjs` and the release workflow publish; renaming one there turns every update into "Download".
- The setup that runs is the new release's, so a change to `WaitForZest` or `/relaunch` takes effect one release later.
- GitHub allows 60 unauthenticated API requests an hour per address; the 12-hour recheck stays far below that.
