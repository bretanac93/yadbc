//! Updates: whether a newer release is out, and installing it where the app
//! owns its install (install.sh, the Windows setup). Package managers keep
//! theirs: for those the app only says which command updates it.
//!
//! Downloads go through `curl`, which every supported system ships (Windows
//! 10 and later included), like install.sh does.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const REPO: &str = "bretanac93/yadbc";

/// This build's version.
pub const CURRENT: &str = env!("CARGO_PKG_VERSION");

/// How this copy was installed, which decides who updates it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Install {
    /// install.sh: run it again for the new version. `prefix` is where it put
    /// bin/yadbc on Linux; macOS always uses ~/Applications/yadbc.app.
    Script { prefix: Option<PathBuf> },
    /// The Windows setup wizard, installed for everyone or for this user.
    Setup { all_users: bool },
    /// A package manager's: the command that updates it.
    Managed(&'static str),
    /// A zip, an AppImage, a source build: the release page.
    Manual,
}

impl Install {
    /// Whether the app can install the update itself.
    pub fn automatic(&self) -> bool {
        matches!(self, Install::Script { .. } | Install::Setup { .. })
    }
}

/// How the app at `exe` was installed. `exists` and `writable` probe the
/// disk, so tests can describe one.
pub fn detect(exe: &Path, os: &str, appimage: bool, exists: impl Fn(&Path) -> bool, writable: impl Fn(&Path) -> bool) -> Install {
    let path = exe.to_string_lossy().replace('\\', "/");
    let lower = path.to_lowercase();
    // From the normalized path, so Windows paths parse the same on any OS (tests).
    let dir = Path::new(path.rsplit_once('/').map_or("", |(dir, _)| dir));
    if appimage {
        return Install::Manual;
    }
    if path.starts_with("/nix/store/") {
        return Install::Managed("nix profile upgrade yadbc");
    }
    match os {
        "windows" if lower.contains("/scoop/apps/") => Install::Managed("scoop update yadbc"),
        // Inno Setup leaves its uninstaller beside the app.
        "windows" if exists(&dir.join("unins000.exe")) => Install::Setup { all_users: !lower.contains("/appdata/local/") },
        // install.sh puts the app in ~/Applications; the cask, in /Applications.
        "macos" if path.ends_with("/Applications/yadbc.app/Contents/MacOS/yadbc") && !path.starts_with("/Applications/") => {
            Install::Script { prefix: None }
        }
        "macos" if path.contains("/Applications/yadbc.app/") => Install::Managed("brew upgrade --cask yadbc"),
        // install.sh's layout: <prefix>/bin/yadbc beside <prefix>/share/applications.
        // A distro package has the same, in a folder the user can't write.
        "linux" => match dir.parent() {
            Some(prefix)
                if dir.ends_with("bin")
                    && exists(&prefix.join("share/applications/com.cesarbretana.yadbc.desktop"))
                    && writable(dir) =>
            {
                Install::Script { prefix: Some(prefix.to_path_buf()) }
            }
            _ => Install::Manual,
        },
        _ => Install::Manual,
    }
}

/// How this running copy was installed.
pub fn this_install() -> Install {
    let Ok(exe) = std::env::current_exe().and_then(|p| p.canonicalize()) else {
        return Install::Manual;
    };
    let writable = |dir: &Path| {
        let probe = dir.join(format!(".yadbc-write-{}", std::process::id()));
        std::fs::write(&probe, b"").and_then(|_| std::fs::remove_file(&probe)).is_ok()
    };
    detect(&exe, std::env::consts::OS, std::env::var_os("APPIMAGE").is_some(), |p| p.exists(), writable)
}

/// `latest` ("v1.2.0") if it is a newer version than `current` ("1.1.0").
pub fn newer(current: &str, latest: &str) -> Option<String> {
    fn parse(v: &str) -> Option<(u64, u64, u64)> {
        let mut parts = v.trim().trim_start_matches('v').split('.').map(|p| p.parse().ok());
        let version = (parts.next()??, parts.next()??, parts.next()??);
        parts.next().is_none().then_some(version)
    }
    (parse(latest)? > parse(current)?).then(|| latest.trim().trim_start_matches('v').to_string())
}

/// The release notes for a version.
pub fn notes_url(version: &str) -> String {
    format!("https://github.com/{REPO}/releases/tag/v{version}")
}

/// The latest release's version, from where GitHub redirects /releases/latest.
pub fn latest() -> Result<String, String> {
    let url = curl(&["-fsSLI", "-o", NULL, "-w", "%{url_effective}", &format!("https://github.com/{REPO}/releases/latest")])?;
    let tag = String::from_utf8_lossy(&url).rsplit('/').next().unwrap_or_default().to_string();
    newer("0.0.0", &tag).ok_or_else(|| format!("no release version in {}", String::from_utf8_lossy(&url)))
}

/// What to do once the new version is installed.
#[derive(Debug, PartialEq, Eq)]
pub enum Installed {
    /// Start this program, the new version, and quit.
    Restart(PathBuf),
    /// Downloaded and checked: run it and quit, so it can replace the app.
    Setup(Setup),
}

/// The Windows installer, ready to run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Setup {
    path: PathBuf,
    all_users: bool,
}

impl Setup {
    /// Starts it. Quit right after: it replaces the app and starts it again.
    pub fn start(&self) -> Result<(), String> {
        // Silent, into the same place; /RELAUNCH=1 starts yadbc afterwards
        // (packaging/windows/yadbc.iss).
        let mut setup = Command::new(&self.path);
        setup.args(["/VERYSILENT", "/SUPPRESSMSGBOXES", "/NORESTART", "/CLOSEAPPLICATIONS", "/RELAUNCH=1"]);
        setup.arg(if self.all_users { "/ALLUSERS" } else { "/CURRENTUSER" });
        spawn_detached(&mut setup).map_err(|e| format!("couldn't start the installer: {e}"))
    }
}

/// Install `version`. Blocks for the download; run it off the UI thread.
pub fn install(how: &Install, version: &str) -> Result<Installed, String> {
    let tag = format!("v{version}");
    let dir = std::env::temp_dir().join(format!("yadbc-update-{}", std::process::id()));
    std::fs::create_dir_all(&dir).map_err(|e| format!("couldn't make {}: {e}", dir.display()))?;
    match how {
        // The new version's own install.sh: it checks the download against
        // SHA256SUMS and lays the files out as it did the first time.
        Install::Script { prefix } => {
            let script = dir.join("install.sh");
            curl(&["-fsSL", "-o", &script.to_string_lossy(), &format!("https://raw.githubusercontent.com/{REPO}/{tag}/install.sh")])?;
            let mut sh = Command::new("sh");
            sh.arg(&script).env("YADBC_VERSION", &tag).stdin(Stdio::null());
            if let Some(prefix) = prefix {
                sh.env("PREFIX", prefix);
            }
            let out = sh.output().map_err(|e| format!("couldn't run install.sh: {e}"))?;
            let _ = std::fs::remove_dir_all(&dir);
            if !out.status.success() {
                return Err(format!("install.sh failed: {}", String::from_utf8_lossy(&out.stderr).trim()));
            }
            // The same path now holds the new version.
            let exe = std::env::current_exe().map_err(|e| e.to_string())?;
            let exe = exe.to_string_lossy();
            Ok(Installed::Restart(PathBuf::from(exe.strip_suffix(" (deleted)").unwrap_or(&exe))))
        }
        Install::Setup { all_users } => {
            const SETUP: &str = "yadbc-windows-x86_64-setup.exe";
            let base = format!("https://github.com/{REPO}/releases/download/{tag}");
            let setup = dir.join(SETUP);
            curl(&["-fsSL", "-o", &setup.to_string_lossy(), &format!("{base}/{SETUP}")])?;
            let sums = String::from_utf8_lossy(&curl(&["-fsSL", &format!("{base}/SHA256SUMS")])?).into_owned();
            let bytes = std::fs::read(&setup).map_err(|e| e.to_string())?;
            check_sum(&sums, SETUP, &bytes)?;
            Ok(Installed::Setup(Setup { path: setup, all_users: *all_users }))
        }
        Install::Managed(_) | Install::Manual => Err("this copy isn't updated by the app".into()),
    }
}

/// Whether `bytes` match `file`'s line in a SHA256SUMS file.
fn check_sum(sums: &str, file: &str, bytes: &[u8]) -> Result<(), String> {
    use sha2::{Digest, Sha256};
    let expected = sums
        .lines()
        .find_map(|l| l.split_once("  ").filter(|(_, name)| name.trim() == file).map(|(sum, _)| sum.to_lowercase()))
        .ok_or_else(|| format!("{file} is missing from SHA256SUMS"))?;
    let actual = format!("{:x}", Sha256::digest(bytes));
    if actual == expected { Ok(()) } else { Err(format!("{file} doesn't match its checksum; nothing was installed")) }
}

/// Start a program that outlives this one, with no console or terminal.
pub fn spawn_detached(command: &mut Command) -> std::io::Result<()> {
    command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(command, 0);
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(command, 0x0000_0008); // DETACHED_PROCESS
    command.spawn().map(drop)
}

const NULL: &str = if cfg!(windows) { "NUL" } else { "/dev/null" };

/// Run curl and return what it printed.
fn curl(args: &[&str]) -> Result<Vec<u8>, String> {
    let mut command = Command::new("curl");
    command.args(["--max-time", "300", "--retry", "2"]).args(args).stdin(Stdio::null());
    // The app has no console on Windows: don't flash one up for curl.
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut command, 0x0800_0000); // CREATE_NO_WINDOW
    let out = command.output().map_err(|e| format!("couldn't run curl: {e}"))?;
    if out.status.success() {
        Ok(out.stdout)
    } else {
        Err(format!("download failed: {}", String::from_utf8_lossy(&out.stderr).trim()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_higher_version_is_newer() {
        assert_eq!(newer("1.1.0", "v1.2.0").as_deref(), Some("1.2.0"));
        assert_eq!(newer("1.1.0", "v1.1.1").as_deref(), Some("1.1.1"));
        assert_eq!(newer("1.9.0", "v1.10.0").as_deref(), Some("1.10.0"));
        assert_eq!(newer("1.1.0", "v1.1.0"), None);
        assert_eq!(newer("1.2.0", "v1.1.9"), None);
        for odd in ["", "latest", "v1.2", "v1.2.0-rc1", "v1.2.0.1"] {
            assert_eq!(newer("1.1.0", odd), None, "{odd:?}");
        }
    }

    #[test]
    fn each_install_is_updated_by_its_owner() {
        let detect = |exe: &str, os: &str, files: &[&str], writable: bool| {
            detect(Path::new(exe), os, false, |p| files.iter().any(|f| Path::new(f) == p), |_| writable)
        };
        let desktop = "/home/ada/.local/share/applications/com.cesarbretana.yadbc.desktop";
        assert_eq!(
            detect("/home/ada/.local/bin/yadbc", "linux", &[desktop], true),
            Install::Script { prefix: Some("/home/ada/.local".into()) }
        );
        // A distro package: the same layout, but the user can't write it.
        let system = "/usr/share/applications/com.cesarbretana.yadbc.desktop";
        assert_eq!(detect("/usr/bin/yadbc", "linux", &[system], false), Install::Manual);
        // A source build or an unpacked tarball.
        assert_eq!(detect("/home/ada/yadbc/target/release/yadbc", "linux", &[], true), Install::Manual);
        assert_eq!(detect("/nix/store/abc-yadbc-1.1.0/bin/yadbc", "linux", &[], false), Install::Managed("nix profile upgrade yadbc"));

        assert_eq!(detect("/Users/ada/Applications/yadbc.app/Contents/MacOS/yadbc", "macos", &[], true), Install::Script { prefix: None });
        assert_eq!(detect("/Applications/yadbc.app/Contents/MacOS/yadbc", "macos", &[], false), Install::Managed("brew upgrade --cask yadbc"));
        assert_eq!(detect("/Users/ada/Downloads/yadbc.app/Contents/MacOS/yadbc", "macos", &[], true), Install::Manual);

        let mine = r"C:\Users\Ada\AppData\Local\Programs\yadbc\yadbc.exe";
        assert_eq!(
            detect(mine, "windows", &["C:/Users/Ada/AppData/Local/Programs/yadbc/unins000.exe"], true),
            Install::Setup { all_users: false }
        );
        let everyone = r"C:\Program Files\yadbc\yadbc.exe";
        assert_eq!(detect(everyone, "windows", &["C:/Program Files/yadbc/unins000.exe"], false), Install::Setup { all_users: true });
        let scoop = r"C:\Users\Ada\scoop\apps\yadbc\current\yadbc.exe";
        assert_eq!(detect(scoop, "windows", &[], true), Install::Managed("scoop update yadbc"));
        // The portable zip.
        assert_eq!(detect(r"C:\Users\Ada\Downloads\yadbc\yadbc.exe", "windows", &[], true), Install::Manual);

        let appimage = Path::new("/tmp/.mount_yadbc/usr/bin/yadbc");
        assert_eq!(super::detect(appimage, "linux", true, |_| true, |_| true), Install::Manual);
    }

    #[test]
    fn a_download_must_match_its_checksum() {
        let sums = "2c26b46b68ffc68ff99b453c1d30413413422d706483bfa0f98a5e886266e7ae  yadbc-windows-x86_64-setup.exe\n\
                    0000000000000000000000000000000000000000000000000000000000000000  yadbc-windows-x86_64.zip\n";
        assert_eq!(check_sum(sums, "yadbc-windows-x86_64-setup.exe", b"foo"), Ok(()));
        assert!(check_sum(sums, "yadbc-windows-x86_64-setup.exe", b"tampered").unwrap_err().contains("doesn't match"));
        assert!(check_sum(sums, "yadbc-linux-x86_64.tar.gz", b"foo").unwrap_err().contains("missing"));
    }
}
