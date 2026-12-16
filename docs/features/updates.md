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
  - The Linux AppImage (`Zest_<version>_amd64.AppImage`, run with `$APPIMAGE` set): "Update" downloads the new AppImage, puts it in place of the old file in one rename (so a failure leaves the old one whole), and quits; Zest starts again from the new file once the old process has exited. No password. The folder holding the AppImage must be writable; if not, the toast says so.
  - The Linux .deb or .rpm (Zest at `/usr/bin/zest-desktop`; dpkg's `zest.list` means the .deb, an `rpm` binary the .rpm): "Update" downloads the package and asks for your password through the system prompt (`pkexec`), which installs it with `apt-get`, or with `dnf`, `zypper` or `rpm -U` for the .rpm. Zest stays open while it waits; once installed it quits and starts again. A dismissed prompt leaves Zest running with "The update was cancelled."
  - Anything else (a development build): "Download" opens the release page.
- The download goes into the temp folder and is used only if its SHA256 matches the release's `SHA256SUMS-windows.txt` or `SHA256SUMS-linux.txt`; otherwise it is deleted and the row says why in a toast. Only URLs under the project's GitHub releases are downloaded or opened.
- While a chat in any Zest window is mid-turn, "Update" refuses with "Let the running chat finish, then update.", because the update quits every window.
- A copy of Zest from before this feature updates by hand once; every release after that updates from the row.

## How it works
1. `updater::check` (`crates/desktop/src/updater.rs`) gets `releases/latest`, and `plan` keeps it only if `newer(CURRENT, tag)`. `install_kind` asks `windows_kind` (`uninstall.exe` beside `current_exe` means `Install::Setup`, a path under `%ProgramFiles%` `Install::Msi`) or `linux_kind` (`$APPIMAGE` naming a file means `Install::AppImage`; `/usr/bin/zest-desktop` with `/var/lib/dpkg/info/zest.list` `Install::Deb`, with `/usr/bin/rpm` `Install::Rpm`); anything else is `Install::Other`. `plan` picks that install's asset and its platform's sums file, both under `RELEASES`; a missing one turns the update into `Install::Other`.
2. `updater::download` reads the sums (64 KiB at most), finds the installer's line with `checksum`, streams the installer (400 MiB at most) into `<temp>/zest-update-<version>/` while hashing it, and compares the SHA256.
3. `updater::install` takes it from there. On Windows, `run` starts the setup with `/S /relaunch`, or `msiexec.exe /i <msi> /passive` from `%SystemRoot%\System32`, with no handles to Zest. For the AppImage, `swap` copies the download next to `$APPIMAGE` as `.<name>.update`, makes it executable and renames it over the old file. For a package, `package_command` picks `/usr/bin/apt-get install -y`, or `dnf install -y --nogpgcheck`, `zypper --non-interactive install --allow-unsigned-rpm` or `rpm -U` (the checksum is already checked and the packages are unsigned), and `pkexec` runs it while Zest waits; its exit codes 126 and 127 mean the prompt was dismissed. On Linux, `restart_after_exit` then starts a `/bin/sh` in its own process group that waits for Zest's process id to go away and execs the new Zest with `--launcher`.
4. `workspace/updates.rs`: `watch_updates` runs the check on `native::executor()` from `Workspace::new` and keeps the loop in `update_watch`, so it ends with the window. `UpdateState::found` never replaces `Installing`. `install_update` checks `any_turn_running` across the windows whose root is a `Workspace`, then downloads, runs and calls `cx.quit()`; an error puts the row back and shows a toast. `update_row` is drawn in the sidebar between the chat list and the footer (`workspace/chrome.rs`).
5. The setup (`packaging/gpui/windows/installer.nsi`): `WaitForZest` retries opening `zest-desktop.exe` for writing for up to 20 s before `File` replaces it, and `.onInstSuccess` runs `zest-desktop.exe --launcher` when the command line has `/relaunch`.

## Verify
- `cargo test --locked --release --manifest-path crates/desktop/Cargo.toml -- updater updates::` covers version order, the asset and sums each install gets (Windows and Linux), refusing URLs outside the project's releases, the sums format, the install kinds on both systems, which package manager each package goes to, the AppImage swap (whole, executable, and a failed swap keeping the old file), and that a check never interrupts an install.
- `-- --ignored updater::` downloads the latest release's setup and checks it against its sums (needs the network).
- The setup itself: build it with `npm run gpui:package`, install the previous release, then let that copy update. Running a setup on a computer replaces its Zest install and Start menu entry.
- On Linux: run the previous release's AppImage from a writable folder and let it update, or install the previous .deb or .rpm and update (the system prompt asks for the password).

## Pitfalls
- The asset names in `plan` (`Zest_<version>_x64-setup.exe`, `Zest_<version>_x64_en-US.msi`, `Zest_<version>_amd64.AppImage`, `Zest_<version>_amd64.deb`, `Zest-<version>-1.x86_64.rpm`, and the two sums files) must match what `scripts/package-gpui.mjs`, `packaging/gpui/linux/package.sh` and the release workflow publish; renaming one there turns every update into "Download".
- Without a polkit agent (some minimal window managers) `pkexec` cannot ask, and a package update fails with a toast; the AppImage needs no prompt.
- The setup that runs is the new release's, so a change to `WaitForZest` or `/relaunch` takes effect one release later.
- GitHub allows 60 unauthenticated API requests an hour per address; the 12-hour recheck stays far below that.
