//! Updates Zest from its GitHub releases. The app asks GitHub's public releases
//! API for the latest release (one anonymous request, nothing about the user),
//! downloads the installer that matches how this copy was installed, checks it
//! against the release's SHA256 sums, and runs it.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;

const LATEST: &str = "https://api.github.com/repos/LemonMantis5571/Zest-Harness/releases/latest";
/// Every URL Zest downloads from or opens starts here.
const RELEASES: &str = "https://github.com/LemonMantis5571/Zest-Harness/releases/";
const SUMS_WINDOWS: &str = "SHA256SUMS-windows.txt";
const SUMS_LINUX: &str = "SHA256SUMS-linux.txt";
/// Where the .deb and .rpm packages put Zest.
const PACKAGED: &str = "/usr/bin/zest-desktop";
const MAX_INSTALLER_BYTES: u64 = 400 * 1024 * 1024;
const MAX_SUMS_BYTES: usize = 64 * 1024;

/// This build's release version, from the workspace `Cargo.toml` (`build.rs`).
pub const CURRENT: &str = env!("ZEST_VERSION");

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Asset {
    pub name: String,
    pub browser_download_url: String,
    #[serde(default)]
    pub size: u64,
}

#[derive(Debug, Deserialize)]
struct Release {
    tag_name: String,
    html_url: String,
    #[serde(default)]
    assets: Vec<Asset>,
}

/// How this copy of Zest was installed, which decides how it updates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Install {
    /// The per-user setup, which leaves `uninstall.exe` beside Zest. It runs
    /// silently and starts Zest again.
    Setup,
    /// The per-machine MSI under Program Files, with Windows' own progress
    /// window and permission prompt.
    Msi,
    /// A Linux AppImage (`$APPIMAGE`): Zest swaps the file for the new one and
    /// starts it, with no password.
    AppImage,
    /// The .deb package: the system asks for a password (`pkexec`) and apt
    /// installs it, then Zest starts again.
    Deb,
    /// The .rpm package, the same way through dnf, zypper or rpm.
    Rpm,
    /// A development build or anything else: Zest opens the release page.
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Update {
    pub version: String,
    pub page: String,
    pub install: Install,
    /// The installer and the checksum file that lists it, for all but `Other`.
    files: Option<(Asset, Asset)>,
}

/// `[major, minor, patch]` of a tag such as `v0.7.0` or `0.7.0-rc.1`.
pub fn version(tag: &str) -> Option<[u64; 3]> {
    let core = tag.trim().trim_start_matches('v').split(['-', '+']).next()?;
    let mut parts = core.split('.').map(|part| part.parse::<u64>().ok());
    let numbers = [parts.next()??, parts.next()??, parts.next()??];
    parts.next().is_none().then_some(numbers)
}

/// Whether `latest` is a newer release than `current`. A stable release is
/// newer than its own pre-releases.
pub fn newer(current: &str, latest: &str) -> bool {
    let pre = |v: &str| v.trim_start_matches('v').contains('-');
    match (version(current), version(latest)) {
        (Some(have), Some(out)) => out > have || (out == have && pre(current) && !pre(latest)),
        _ => false,
    }
}

/// How the running copy was installed.
pub fn install_kind() -> Install {
    let Ok(exe) = std::env::current_exe() else { return Install::Other };
    if cfg!(windows) {
        let program_files = std::env::var_os("ProgramFiles").map(PathBuf::from);
        windows_kind(&exe, program_files.as_deref())
    } else if cfg!(target_os = "linux") {
        let appimage = std::env::var_os("APPIMAGE").map(PathBuf::from);
        linux_kind(&exe, appimage.as_deref(), Path::new("/"))
    } else {
        Install::Other
    }
}

/// The setup leaves `uninstall.exe` beside Zest; the MSI installs under
/// Program Files.
fn windows_kind(exe: &Path, program_files: Option<&Path>) -> Install {
    let dir = exe.parent();
    if dir.is_some_and(|dir| dir.join("uninstall.exe").is_file()) {
        return Install::Setup;
    }
    let lower = |path: &Path| path.to_string_lossy().to_lowercase();
    if program_files.is_some_and(|root| lower(exe).starts_with(&lower(root))) {
        return Install::Msi;
    }
    Install::Other
}

/// An AppImage runs with `$APPIMAGE` naming its file. The packages put Zest
/// in /usr/bin: dpkg keeps a file list for the .deb, and an rpm system has rpm.
/// `root` is `/` but for tests.
fn linux_kind(exe: &Path, appimage: Option<&Path>, root: &Path) -> Install {
    if appimage.is_some_and(Path::is_file) {
        return Install::AppImage;
    }
    if exe == Path::new(PACKAGED) {
        if root.join("var/lib/dpkg/info/zest.list").is_file() {
            return Install::Deb;
        }
        if root.join("usr/bin/rpm").is_file() {
            return Install::Rpm;
        }
    }
    Install::Other
}

fn trusted(url: &str) -> bool {
    url.starts_with(RELEASES) && !url.contains("..")
}

/// The update `release` offers this install, or `None` when it is not newer.
fn plan(release: Release, install: Install, current: &str) -> Option<Update> {
    if !newer(current, &release.tag_name) || !trusted(&release.html_url) {
        return None;
    }
    let version = release.tag_name.trim().trim_start_matches('v').to_string();
    let wanted = match install {
        Install::Setup => Some((format!("Zest_{version}_x64-setup.exe"), SUMS_WINDOWS)),
        Install::Msi => Some((format!("Zest_{version}_x64_en-US.msi"), SUMS_WINDOWS)),
        Install::AppImage => Some((format!("Zest_{version}_amd64.AppImage"), SUMS_LINUX)),
        Install::Deb => Some((format!("Zest_{version}_amd64.deb"), SUMS_LINUX)),
        Install::Rpm => Some((format!("Zest-{version}-1.x86_64.rpm"), SUMS_LINUX)),
        Install::Other => None,
    };
    let find = |name: &str| {
        release
            .assets
            .iter()
            .find(|asset| asset.name == name && trusted(&asset.browser_download_url))
            .cloned()
    };
    let files = wanted.and_then(|(name, sums)| Some((find(&name)?, find(sums)?)));
    // A release without the installer this copy needs still has its page.
    let install = if files.is_some() { install } else { Install::Other };
    Some(Update {
        version,
        page: release.html_url,
        install,
        files,
    })
}

/// The SHA256 that `sums` (`<hash>  <name>` lines) lists for `name`.
pub fn checksum(sums: &str, name: &str) -> Option<String> {
    sums.lines().find_map(|line| {
        let mut parts = line.split_whitespace();
        let (hash, file) = (parts.next()?, parts.next()?);
        let hex = hash.len() == 64 && hash.chars().all(|c| c.is_ascii_hexdigit());
        (hex && file.trim_start_matches('*') == name).then(|| hash.to_ascii_lowercase())
    })
}

fn client(timeout: Duration) -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .user_agent("zest-desktop")
        .connect_timeout(Duration::from_secs(15))
        .timeout(timeout)
        .build()
        .map_err(|e| e.to_string())
}

fn offline(error: reqwest::Error) -> String {
    format!("Could not reach GitHub: {error}")
}

/// Asks GitHub for the latest release. `None` when this copy is up to date.
pub async fn check() -> Result<Option<Update>, String> {
    let release = client(Duration::from_secs(30))?
        .get(LATEST)
        .header(reqwest::header::ACCEPT, "application/vnd.github+json")
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(offline)?
        .json::<Release>()
        .await
        .map_err(offline)?;
    Ok(plan(release, install_kind(), CURRENT))
}

/// Downloads the update's installer into the temp folder and returns its path
/// once its SHA256 matches the release's sums.
pub async fn download(update: &Update) -> Result<PathBuf, String> {
    let (installer, sums) = update
        .files
        .as_ref()
        .ok_or("This copy of Zest updates from its download page.")?;
    if installer.size > MAX_INSTALLER_BYTES || installer.name.contains(['/', '\\']) {
        return Err("The release's installer is not one Zest can use.".into());
    }
    let client = client(Duration::from_secs(600))?;
    let sums = client
        .get(&sums.browser_download_url)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(offline)?
        .bytes()
        .await
        .map_err(offline)?;
    let sums = String::from_utf8_lossy(&sums[..sums.len().min(MAX_SUMS_BYTES)]);
    let expected = checksum(&sums, &installer.name)
        .ok_or("The release does not list a checksum for its installer.")?;

    let dir = std::env::temp_dir().join(format!("zest-update-{}", update.version));
    tokio::fs::create_dir_all(&dir).await.map_err(|e| e.to_string())?;
    let path = dir.join(&installer.name);
    let mut response = client
        .get(&installer.browser_download_url)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(offline)?;
    let mut file = tokio::fs::File::create(&path).await.map_err(|e| e.to_string())?;
    let mut hasher = Sha256::new();
    let mut total = 0u64;
    while let Some(chunk) = response.chunk().await.map_err(offline)? {
        total += chunk.len() as u64;
        if total > MAX_INSTALLER_BYTES {
            drop(file);
            let _ = tokio::fs::remove_file(&path).await;
            return Err("The release's installer is not one Zest can use.".into());
        }
        hasher.update(&chunk);
        file.write_all(&chunk).await.map_err(|e| e.to_string())?;
    }
    file.flush().await.map_err(|e| e.to_string())?;
    drop(file);
    let actual: String = hasher.finalize().iter().map(|b| format!("{b:02x}")).collect();
    if actual != expected {
        let _ = tokio::fs::remove_file(&path).await;
        return Err("The download does not match the release's checksum, so Zest did not run it.".into());
    }
    Ok(path)
}

/// Installs the downloaded `file`. `Ok` means Zest should quit now: the
/// Windows installer, or a restart that waits for Zest to exit, takes over.
/// The Linux packages wait here for the password prompt and the package
/// manager, so a cancelled prompt leaves Zest running.
pub async fn install(file: &Path, install: Install) -> Result<(), String> {
    match install {
        Install::Setup | Install::Msi => run(file, install),
        Install::AppImage => {
            let target = std::env::var_os("APPIMAGE")
                .map(PathBuf::from)
                .ok_or("This copy of Zest is not running from an AppImage.")?;
            swap(file, &target).await?;
            restart_after_exit(&target)
        }
        Install::Deb | Install::Rpm => {
            use zest_core::process_job::HideConsoleWindow;
            let (program, args) = package_command(install, file, Path::new("/"))
                .ok_or("No package manager Zest knows was found. Install the update from the release page.")?;
            let status = tokio::process::Command::new("pkexec")
                .arg(program)
                .args(args)
                .hide_console_window()
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .await
                .map_err(|e| format!("Could not ask for permission to install (pkexec): {e}"))?;
            match status.code() {
                Some(0) => restart_after_exit(Path::new(PACKAGED)),
                // pkexec: the prompt was dismissed or the password refused.
                Some(126 | 127) => Err("The update was cancelled.".into()),
                _ => Err(format!("The package manager could not install the update ({status}).")),
            }
        }
        Install::Other => Err("This copy of Zest updates from its download page.".into()),
    }
}

/// What installs the package `file` as root, under `root` (`/` but for tests).
fn package_command(install: Install, file: &Path, root: &Path) -> Option<(PathBuf, Vec<std::ffi::OsString>)> {
    let tool = |name: &str| Some(root.join("usr/bin").join(name)).filter(|path| path.is_file());
    let with_file = |args: &[&str]| {
        let mut args: Vec<std::ffi::OsString> = args.iter().map(Into::into).collect();
        args.push(file.into());
        args
    };
    match install {
        Install::Deb => Some((tool("apt-get")?, with_file(&["install", "-y"]))),
        // The checksum is already checked; the packages carry no signature.
        Install::Rpm => tool("dnf")
            .map(|dnf| (dnf, with_file(&["install", "-y", "--nogpgcheck"])))
            .or_else(|| tool("zypper").map(|z| (z, with_file(&["--non-interactive", "install", "--allow-unsigned-rpm"]))))
            .or_else(|| tool("rpm").map(|rpm| (rpm, with_file(&["-U"])))),
        _ => None,
    }
}

/// Puts `new` in place of the AppImage at `target` in one rename, so a
/// failure leaves the old one whole. The running copy keeps its old file open.
async fn swap(new: &Path, target: &Path) -> Result<(), String> {
    let cannot = |e: std::io::Error| format!("Zest cannot replace {}: {e}", target.display());
    let name = target.file_name().ok_or("The AppImage has no file name.")?;
    let staged = target.with_file_name(format!(".{}.update", name.to_string_lossy()));
    tokio::fs::copy(new, &staged).await.map_err(cannot)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tokio::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755))
            .await
            .map_err(cannot)?;
    }
    if let Err(e) = tokio::fs::rename(&staged, target).await {
        let _ = tokio::fs::remove_file(&staged).await;
        return Err(cannot(e));
    }
    Ok(())
}

/// Starts `program` once this process has exited, from a shell that
/// outlives it. Two copies never run at once.
fn restart_after_exit(program: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        use std::process::{Command, Stdio};
        use zest_core::process_job::HideConsoleWindow;
        const RESTART: &str = r#"while kill -0 "$1" 2>/dev/null; do sleep 0.2; done; exec "$2" --launcher"#;
        Command::new("/bin/sh")
            .args(["-c", RESTART, "zest-restart"])
            .arg(std::process::id().to_string())
            .arg(program)
            .hide_console_window()
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .map(drop)
            .map_err(|e| format!("Updated, but could not start Zest again: {e}"))
    }
    #[cfg(not(unix))]
    {
        let _ = program;
        Ok(())
    }
}

/// Starts the Windows installer on its own, to outlive Zest, which quits next.
fn run(installer: &Path, install: Install) -> Result<(), String> {
    use std::ffi::OsString;
    use std::process::{Command, Stdio};
    use zest_core::process_job::HideConsoleWindow;

    let (program, args): (PathBuf, Vec<OsString>) = match install {
        // `/relaunch` makes the setup start Zest again when it is done.
        Install::Setup => (installer.to_path_buf(), vec!["/S".into(), "/relaunch".into()]),
        Install::Msi => {
            let system = std::env::var_os("SystemRoot").map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from);
            let msiexec = system.join("System32").join("msiexec.exe");
            (msiexec, vec!["/i".into(), installer.into(), "/passive".into()])
        }
        _ => return Err("This copy of Zest updates from its download page.".into()),
    };
    // Both are windowed programs; this only keeps a console from opening.
    Command::new(program)
        .args(args)
        .hide_console_window()
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(drop)
        .map_err(|e| format!("Could not start the installer: {e}"))
}

#[cfg(test)]
pub mod tests_support {
    /// An update to `version` that opens its release page.
    pub fn update(version: &str) -> Option<super::Update> {
        Some(super::Update {
            version: version.into(),
            page: format!("{}tag/v{version}", super::RELEASES),
            install: super::Install::Other,
            files: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn release(tag: &str, names: &[&str]) -> Release {
        Release {
            tag_name: tag.into(),
            html_url: format!("{RELEASES}tag/{tag}"),
            assets: names
                .iter()
                .map(|name| Asset {
                    name: (*name).into(),
                    browser_download_url: format!("{RELEASES}download/{tag}/{name}"),
                    size: 1,
                })
                .collect(),
        }
    }

    #[test]
    fn this_build_knows_its_release_version() {
        let root = include_str!("../../../Cargo.toml");
        assert!(version(CURRENT).is_some_and(|v| v != [0, 0, 0]), "{CURRENT}");
        assert!(root.contains(&format!("version = \"{CURRENT}\"")), "the workspace version is {CURRENT}");
    }

    #[test]
    fn only_a_later_release_is_an_update() {
        assert_eq!(version("v0.7.0"), Some([0, 7, 0]));
        assert_eq!(version("0.10.2-rc.1"), Some([0, 10, 2]));
        assert_eq!(version("v1.2"), None);
        assert!(newer("0.6.0", "v0.7.0"));
        assert!(newer("0.6.0", "v0.6.1"));
        assert!(newer("0.9.0", "v0.10.0"), "numbers, not text");
        assert!(newer("0.7.0-rc.1", "v0.7.0"), "the stable release follows its candidates");
        assert!(!newer("0.7.0", "v0.7.0"));
        assert!(!newer("0.7.0", "v0.6.9"));
        assert!(!newer("0.7.0", "nightly"));
    }

    #[test]
    fn each_install_gets_its_own_installer_and_the_sums() {
        let names = ["Zest_0.7.0_x64-setup.exe", "Zest_0.7.0_x64_en-US.msi", SUMS_WINDOWS, "zest.exe"];
        let setup = plan(release("v0.7.0", &names), Install::Setup, "0.6.0").unwrap();
        assert_eq!(setup.version, "0.7.0");
        let (installer, sums) = setup.files.unwrap();
        assert_eq!((installer.name.as_str(), sums.name.as_str()), ("Zest_0.7.0_x64-setup.exe", SUMS_WINDOWS));
        let msi = plan(release("v0.7.0", &names), Install::Msi, "0.6.0").unwrap();
        assert_eq!(msi.files.unwrap().0.name, "Zest_0.7.0_x64_en-US.msi");

        let page = plan(release("v0.7.0", &names), Install::Other, "0.6.0").unwrap();
        assert_eq!((page.install, page.files), (Install::Other, None));
        let missing = plan(release("v0.7.0", &[SUMS_WINDOWS]), Install::Setup, "0.6.0").unwrap();
        assert_eq!(missing.install, Install::Other, "no installer: open the page instead");
        assert_eq!(plan(release("v0.7.0", &names), Install::Setup, "0.7.0"), None);
    }

    #[test]
    fn each_linux_install_gets_its_own_package_and_the_linux_sums() {
        let names = [
            "Zest_0.7.0_amd64.AppImage",
            "Zest_0.7.0_amd64.deb",
            "Zest-0.7.0-1.x86_64.rpm",
            SUMS_LINUX,
            SUMS_WINDOWS,
        ];
        for (install, package) in [
            (Install::AppImage, "Zest_0.7.0_amd64.AppImage"),
            (Install::Deb, "Zest_0.7.0_amd64.deb"),
            (Install::Rpm, "Zest-0.7.0-1.x86_64.rpm"),
        ] {
            let update = plan(release("v0.7.0", &names), install, "0.6.0").unwrap();
            assert_eq!(update.install, install);
            let (file, sums) = update.files.unwrap();
            assert_eq!((file.name.as_str(), sums.name.as_str()), (package, SUMS_LINUX));
        }
        let windows_sums_only = plan(release("v0.7.0", &[names[0], SUMS_WINDOWS]), Install::AppImage, "0.6.0");
        assert_eq!(windows_sums_only.unwrap().install, Install::Other, "a package needs the Linux sums");
    }

    #[test]
    fn a_linux_copy_is_an_appimage_a_deb_or_an_rpm() {
        let root = tempfile::tempdir().unwrap();
        let image = root.path().join("Zest_0.6.0_amd64.AppImage");
        std::fs::write(&image, b"").unwrap();
        let mounted = Path::new("/tmp/.mount_Zest/usr/bin/zest-desktop");
        assert_eq!(linux_kind(mounted, Some(&image), root.path()), Install::AppImage);
        assert_eq!(linux_kind(mounted, Some(&root.path().join("gone")), root.path()), Install::Other);

        let packaged = Path::new(PACKAGED);
        assert_eq!(linux_kind(packaged, None, root.path()), Install::Other, "no package database");
        std::fs::create_dir_all(root.path().join("usr/bin")).unwrap();
        std::fs::write(root.path().join("usr/bin/rpm"), b"").unwrap();
        assert_eq!(linux_kind(packaged, None, root.path()), Install::Rpm);
        std::fs::create_dir_all(root.path().join("var/lib/dpkg/info")).unwrap();
        std::fs::write(root.path().join("var/lib/dpkg/info/zest.list"), b"").unwrap();
        assert_eq!(linux_kind(packaged, None, root.path()), Install::Deb);
        assert_eq!(linux_kind(Path::new("/home/me/zest/target/release/zest-desktop"), None, root.path()), Install::Other);
    }

    #[test]
    fn each_package_goes_to_the_package_manager_the_system_has() {
        let root = tempfile::tempdir().unwrap();
        let bin = root.path().join("usr/bin");
        std::fs::create_dir_all(&bin).unwrap();
        let file = Path::new("/tmp/zest-update-0.7.0/Zest-0.7.0-1.x86_64.rpm");
        assert_eq!(package_command(Install::Rpm, file, root.path()), None);
        let args = |list: &[&str]| list.iter().map(std::ffi::OsString::from).collect::<Vec<_>>();
        std::fs::write(bin.join("rpm"), b"").unwrap();
        assert_eq!(package_command(Install::Rpm, file, root.path()), Some((bin.join("rpm"), args(&["-U", &file.to_string_lossy()]))));
        std::fs::write(bin.join("zypper"), b"").unwrap();
        assert_eq!(package_command(Install::Rpm, file, root.path()).unwrap().0, bin.join("zypper"));
        std::fs::write(bin.join("dnf"), b"").unwrap();
        assert_eq!(
            package_command(Install::Rpm, file, root.path()),
            Some((bin.join("dnf"), args(&["install", "-y", "--nogpgcheck", &file.to_string_lossy()])))
        );
        let deb = Path::new("/tmp/zest-update-0.7.0/Zest_0.7.0_amd64.deb");
        assert_eq!(package_command(Install::Deb, deb, root.path()), None, "no apt-get");
        std::fs::write(bin.join("apt-get"), b"").unwrap();
        assert_eq!(
            package_command(Install::Deb, deb, root.path()),
            Some((bin.join("apt-get"), args(&["install", "-y", &deb.to_string_lossy()])))
        );
    }

    #[test]
    fn an_appimage_is_swapped_whole_and_left_runnable() {
        let dir = tempfile::tempdir().unwrap();
        let (new, target) = (dir.path().join("download"), dir.path().join("Zest.AppImage"));
        std::fs::write(&new, b"new").unwrap();
        std::fs::write(&target, b"old").unwrap();
        tokio::runtime::Runtime::new().unwrap().block_on(swap(&new, &target)).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"new");
        assert!(!dir.path().join(".Zest.AppImage.update").exists(), "nothing staged is left");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&target).unwrap().permissions().mode() & 0o777, 0o755);
        }
        let missing = tokio::runtime::Runtime::new().unwrap().block_on(swap(&dir.path().join("nope"), &target));
        assert!(missing.is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"new", "a failed swap keeps the old file");
    }

    #[test]
    fn nothing_outside_the_projects_releases_is_downloaded_or_opened() {
        let mut elsewhere = release("v0.7.0", &["Zest_0.7.0_x64-setup.exe", SUMS_WINDOWS]);
        elsewhere.assets[0].browser_download_url = "https://example.com/Zest_0.7.0_x64-setup.exe".into();
        let update = plan(elsewhere, Install::Setup, "0.6.0").unwrap();
        assert_eq!(update.install, Install::Other);
        let mut page = release("v0.7.0", &[]);
        page.html_url = "https://example.com/zest".into();
        assert_eq!(plan(page, Install::Setup, "0.6.0"), None);
        assert!(!trusted(&format!("{RELEASES}download/../../evil")));
    }

    #[test]
    fn the_sums_file_names_each_installers_hash() {
        let hash = "AB".repeat(32);
        let sums = format!("{hash}  Zest_0.7.0_x64-setup.exe\n{}  Zest_0.7.0_x64_en-US.msi\n", "cd".repeat(32));
        assert_eq!(checksum(&sums, "Zest_0.7.0_x64-setup.exe"), Some("ab".repeat(32)));
        assert_eq!(checksum(&sums, "Zest_0.7.0_x64_en-US.msi"), Some("cd".repeat(32)));
        assert_eq!(checksum(&sums, "other.exe"), None);
        assert_eq!(checksum("xyz  Zest_0.7.0_x64-setup.exe", "Zest_0.7.0_x64-setup.exe"), None);
    }

    #[test]
    fn the_setup_leaves_an_uninstaller_and_the_msi_lives_in_program_files() {
        let root = tempfile::tempdir().unwrap();
        let setup = root.path().join("Local").join("Zest");
        std::fs::create_dir_all(&setup).unwrap();
        std::fs::write(setup.join("uninstall.exe"), b"").unwrap();
        assert_eq!(windows_kind(&setup.join("zest-desktop.exe"), None), Install::Setup);

        let program_files = root.path().join("Program Files");
        let msi = program_files.join("Zest").join("zest-desktop.exe");
        assert_eq!(windows_kind(&msi, Some(&program_files)), Install::Msi);
        let other = root.path().join("dev").join("zest-desktop.exe");
        assert_eq!(windows_kind(&other, Some(&program_files)), Install::Other);
    }

    /// Downloads the latest release's setup and checks it against its sums.
    /// Needs the network: `cargo test ... -- --ignored updater::`.
    #[test]
    #[ignore]
    fn the_latest_release_downloads_and_matches_its_checksum() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let release = client(Duration::from_secs(30))
                .unwrap()
                .get(LATEST)
                .send()
                .await
                .unwrap()
                .json::<Release>()
                .await
                .unwrap();
            let update = plan(release, Install::Setup, "0.0.1").expect("any release is newer than 0.0.1");
            assert_eq!(update.install, Install::Setup, "the release has a setup and its sums");
            let path = download(&update).await.expect("the download matches its checksum");
            assert!(path.metadata().unwrap().len() > 1_000_000);
            let _ = std::fs::remove_dir_all(path.parent().unwrap());
        });
    }
}
