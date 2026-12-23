//! Updates from the GitHub releases of `TomasekValla/TVIMP`: a check (at start, then from Settings > About), the
//! download of the new exe with its minisign signature, and the swap: the running exe is renamed aside (Windows
//! allows that), the new one takes its name and starts, this one ends. The signature is checked against the key
//! below before anything is written; its signed comment must name the file and a newer version (no downgrade to an
//! older signed build). HTTP goes through the system's curl, like the Last.fm calls.

use std::path::{Path, PathBuf};

use minisign_verify::{PublicKey, Signature};
use semver::Version;
use serde::Deserialize;

pub const REPO: &str = "TomasekValla/TVIMP";
/// From `minisign.pub` (the line starting with `RW`); the secret key signs the releases (see release.yml).
pub const PUBLIC_KEY: &str = "RWT4CFhKLjKvCm0D9JuFGhocziSmUN+Gwpf2vnhPW/LVt2Ky/6yZp06Y";
/// The release file the updater installs.
pub const ASSET: &str = if cfg!(windows) { "TVIMP-windows-x64.exe" } else { "TVIMP-linux-x64" };

#[derive(Debug, Deserialize)]
struct GhRelease {
    tag_name: String,
    html_url: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    assets: Vec<GhAsset>,
}

#[derive(Debug, Deserialize)]
struct GhAsset {
    name: String,
    browser_download_url: String,
}

#[derive(Debug, Clone)]
pub struct Release {
    pub version: Version,
    pub page: String,
    pub exe_url: String,
    pub sig_url: String,
}

#[derive(Debug, Clone)]
pub enum Check {
    Available(Release),
    UpToDate,
    NoReleases,
}

pub fn current() -> Version {
    Version::parse(env!("CARGO_PKG_VERSION")).unwrap_or_else(|_| Version::new(0, 0, 0))
}

pub fn parse_tag(tag: &str) -> Option<Version> {
    Version::parse(tag.trim().trim_start_matches('v')).ok()
}

fn curl() -> PathBuf {
    if cfg!(windows) {
        PathBuf::from(r"C:\Windows\System32\curl.exe")
    } else {
        PathBuf::from("curl")
    }
}

/// The newest stable release newer than this build that carries a signed exe.
fn decide(releases: Vec<GhRelease>, current: &Version) -> Check {
    let mut list: Vec<(Version, GhRelease)> =
        releases.into_iter().filter(|r| !r.draft && !r.prerelease).filter_map(|r| parse_tag(&r.tag_name).map(|v| (v, r))).collect();
    if list.is_empty() {
        return Check::NoReleases;
    }
    list.sort_by(|a, b| b.0.cmp(&a.0));
    for (v, r) in list {
        if v <= *current {
            break;
        }
        let find = |n: &str| r.assets.iter().find(|a| a.name == n).map(|a| a.browser_download_url.clone());
        if let (Some(exe_url), Some(sig_url)) = (find(ASSET), find(&format!("{ASSET}.minisig"))) {
            return Check::Available(Release { version: v, page: r.html_url.clone(), exe_url, sig_url });
        }
    }
    Check::UpToDate
}

/// Asks GitHub (blocking: call it from a thread).
pub fn check() -> Result<Check, String> {
    let mut cmd = crate::sys::quiet(&curl());
    cmd.args(["-s", "-f", "-L", "-m", "20", "-H", "Accept: application/vnd.github+json", "-A", concat!("TVIMP/", env!("CARGO_PKG_VERSION"))]);
    cmd.arg(format!("https://api.github.com/repos/{REPO}/releases?per_page=20"));
    let out = crate::sys::run_capture(cmd, 8 << 20).ok_or("GitHub did not answer")?;
    let releases: Vec<GhRelease> = serde_json::from_slice(&out).map_err(|e| format!("unexpected answer from GitHub: {e}"))?;
    Ok(decide(releases, &current()))
}

/// The signed comment names this exact file and the offered version, and that version is newer than this one.
fn check_comment(comment: &str, offered: &Version, current: &Version) -> Result<(), String> {
    let tokens: Vec<&str> = comment.split_whitespace().collect();
    if !tokens.contains(&format!("file:{ASSET}").as_str()) {
        return Err("the signature is for a different file".into());
    }
    let signed = tokens.iter().find_map(|t| t.strip_prefix("version:")).and_then(parse_tag).ok_or("the signature names no version")?;
    if signed != *offered {
        return Err(format!("the signature is for version {signed}, not {offered}"));
    }
    if signed <= *current {
        return Err(format!("version {signed} is not newer than this one ({current})"));
    }
    Ok(())
}

pub fn verify(data: &[u8], sig_text: &str, key: &str, offered: &Version, current: &Version) -> Result<(), String> {
    let pk = PublicKey::from_base64(key).map_err(|e| format!("bad public key: {e}"))?;
    let sig = Signature::decode(sig_text).map_err(|e| format!("bad signature file: {e}"))?;
    pk.verify(data, &sig, false).map_err(|_| "the signature does not match: not a published TVIMP".to_string())?;
    check_comment(sig.trusted_comment(), offered, current)
}

fn download(url: &str, to: &Path) -> Result<(), String> {
    let mut cmd = crate::sys::quiet(&curl());
    cmd.args(["-s", "-f", "-L", "--connect-timeout", "30", "-A", concat!("TVIMP/", env!("CARGO_PKG_VERSION")), "-o"]).arg(to).arg(url);
    let st = cmd.status().map_err(|e| e.to_string())?;
    if st.success() {
        Ok(())
    } else {
        Err("the download failed".into())
    }
}

/// Downloads and checks the release, then puts it in place of the running exe (the old one renamed to `.old`).
/// Returns the exe path to start. Blocking: call it from a thread.
pub fn install(r: &Release) -> Result<PathBuf, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let dir = exe.parent().ok_or("no folder")?.to_path_buf();
    let tmp = crate::paths::cache_dir().join("update");
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).map_err(|e| e.to_string())?;
    let (file, sig) = (tmp.join(ASSET), tmp.join(format!("{ASSET}.minisig")));
    download(&r.exe_url, &file)?;
    download(&r.sig_url, &sig)?;
    let data = std::fs::read(&file).map_err(|e| e.to_string())?;
    let sig_text = std::fs::read_to_string(&sig).map_err(|e| e.to_string())?;
    verify(&data, &sig_text, PUBLIC_KEY, &r.version, &current())?;
    // the new exe is written next to the old one first (same drive: the renames below cannot fail half-way)
    let new = dir.join(format!("{}.new", exe.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()));
    std::fs::write(&new, &data).map_err(|e| format!("cannot write into {}: {e}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&new, std::fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())?;
    }
    let old = old_path(&exe);
    let _ = std::fs::remove_file(&old);
    std::fs::rename(&exe, &old).map_err(|e| {
        let _ = std::fs::remove_file(&new);
        format!("cannot replace the running TVIMP: {e}")
    })?;
    if let Err(e) = std::fs::rename(&new, &exe) {
        let _ = std::fs::rename(&old, &exe);
        return Err(format!("cannot put the new TVIMP in place: {e}"));
    }
    let _ = std::fs::remove_dir_all(&tmp);
    Ok(exe)
}

fn old_path(exe: &Path) -> PathBuf {
    exe.with_file_name(format!("{}.old", exe.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()))
}

/// At start: the exe an update replaced is removed (it was still running when it was renamed).
pub fn clean_old() {
    if let Ok(exe) = std::env::current_exe() {
        let _ = std::fs::remove_file(old_path(&exe));
    }
}

/// Started by an update (`--after-update <pid>`): waits until the old TVIMP has ended, so this one becomes the one.
#[cfg(windows)]
pub fn wait_for_previous(args: &[String]) {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE};
    let Some(pid) = args.iter().position(|a| a == "--after-update").and_then(|i| args.get(i + 1)).and_then(|p| p.parse::<u32>().ok()) else {
        return;
    };
    unsafe {
        if let Ok(h) = OpenProcess(PROCESS_SYNCHRONIZE, false, pid) {
            let _ = WaitForSingleObject(h, 15_000);
            let _ = CloseHandle(h);
        }
    }
}

#[cfg(not(windows))]
pub fn wait_for_previous(args: &[String]) {
    let Some(pid) = args.iter().position(|a| a == "--after-update").and_then(|i| args.get(i + 1)).and_then(|p| p.parse::<u32>().ok()) else {
        return;
    };
    let proc = PathBuf::from(format!("/proc/{pid}"));
    let end = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while proc.exists() && std::time::Instant::now() < end {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// Starts the new exe and ends this TVIMP (its settings and queue are saved on the way out).
pub fn restart(exe: &Path) {
    let me = std::process::id().to_string();
    if std::process::Command::new(exe).args(["--after-update", &me]).spawn().is_ok() {
        crate::handover::quit();
    }
}

// ---- the UI side ----

thread_local! {
    static FOUND: std::cell::RefCell<Option<Release>> = const { std::cell::RefCell::new(None) };
}

fn set_status(text: String, can_install: bool) {
    if let Some(ui) = crate::ui::app().and_then(|a| a.try_borrow().ok().and_then(|a| a.ui.upgrade())) {
        ui.set_update_status(text.into());
        ui.set_update_ready(can_install);
    }
}

/// Checks in the background; `quiet`: at start, says something only when an update is there.
pub fn check_now(quiet: bool) {
    if !quiet {
        set_status("Checking\u{2026}".into(), false);
    }
    std::thread::spawn(move || {
        let r = check();
        let _ = slint::invoke_from_event_loop(move || match r {
            Ok(Check::Available(rel)) => {
                let v = rel.version.clone();
                FOUND.with(|f| *f.borrow_mut() = Some(rel));
                set_status(format!("TVIMP {v} is out."), true);
                if quiet {
                    if let Some(app) = crate::ui::app() {
                        app.borrow().toast(&format!("TVIMP {v} is out: Settings > About installs it"));
                    }
                }
            }
            Ok(Check::UpToDate) | Ok(Check::NoReleases) => {
                if !quiet {
                    set_status(format!("TVIMP {} is the newest.", env!("CARGO_PKG_VERSION")), false);
                }
            }
            Err(e) => {
                if !quiet {
                    set_status(format!("Could not check: {e}"), false);
                }
            }
        });
    });
}

/// "Install and restart".
pub fn install_found() {
    let Some(rel) = FOUND.with(|f| f.borrow().clone()) else { return };
    set_status(format!("Downloading TVIMP {}\u{2026}", rel.version), false);
    std::thread::spawn(move || {
        let r = install(&rel);
        let _ = slint::invoke_from_event_loop(move || match r {
            Ok(exe) => {
                set_status("Restarting\u{2026}".into(), false);
                restart(&exe);
            }
            Err(e) => set_status(format!("Not updated: {e}"), true),
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rel(tag: &str, pre: bool, assets: &[&str]) -> GhRelease {
        GhRelease {
            tag_name: tag.into(),
            html_url: format!("https://example/{tag}"),
            draft: false,
            prerelease: pre,
            assets: assets.iter().map(|n| GhAsset { name: (*n).into(), browser_download_url: format!("https://example/{n}") }).collect(),
        }
    }

    #[test]
    fn picks_the_newest_signed_stable_release() {
        let sig = format!("{ASSET}.minisig");
        let cur = Version::new(1, 0, 0);
        assert!(matches!(decide(vec![], &cur), Check::NoReleases));
        let same = vec![rel("v1.0.0", false, &[ASSET, &sig])];
        assert!(matches!(decide(same, &cur), Check::UpToDate));
        let pre = vec![rel("v1.1.0-pre.1", true, &[ASSET, &sig])];
        assert!(matches!(decide(pre, &cur), Check::NoReleases));
        let unsigned = vec![rel("v1.2.0", false, &[ASSET]), rel("v1.1.0", false, &[ASSET, &sig])];
        assert!(matches!(decide(unsigned, &cur), Check::Available(r) if r.version == Version::new(1, 1, 0)));
    }

    #[test]
    fn signed_comment_names_file_and_a_newer_version() {
        let v = |s: &str| parse_tag(s).unwrap();
        let ok = format!("timestamp:1\tfile:{ASSET}\tversion:v1.2.0");
        assert!(check_comment(&ok, &v("1.2.0"), &v("1.1.0")).is_ok());
        assert!(check_comment(&ok, &v("1.3.0"), &v("1.1.0")).is_err());
        assert!(check_comment(&ok, &v("1.2.0"), &v("1.2.0")).is_err());
        assert!(check_comment("file:other.exe version:v1.2.0", &v("1.2.0"), &v("1.1.0")).is_err());
        assert!(check_comment(&format!("file:{ASSET}.bak version:v1.2.0"), &v("1.2.0"), &v("1.1.0")).is_err());
    }

    /// A real minisign signature (a throwaway test key, not the release key) over a small file (named as on Windows).
    #[cfg(windows)]
    #[test]
    fn checks_a_real_signature() {
        let key = "RWRNnqtBOBjPsAyOKreLOKChkiK6HmErCTM3Fb4LG6sEYvaK1fKQHH4I";
        let sig = "untrusted comment: signature from minisign secret key\nRURNnqtBOBjPsLYS+CQ5+U/q3wn1cI0YkisuK/RYWz0MgTtpscqtsms4JbQB0ylSb2QL1pEPxCjeMIrCuYwhzxrU4DwRvtg3FQE=\ntrusted comment: timestamp:1\tfile:TVIMP-windows-x64.exe\tversion:v2.0.0\n+CUtU4RaJUYtdBnsfPEDe3poDpQXm72/MgcMYgI4Df85SDU1OEN0OfkKGmL/TavYIwdsR5luWs8ogS5+VOZqCg==\n";
        let data = b"TVIMP signature test\n";
        let (v2, v1) = (Version::new(2, 0, 0), Version::new(1, 0, 0));
        assert!(verify(data, sig, key, &v2, &v1).is_ok());
        // one byte changed
        assert!(verify(b"TVIMP signature test!", sig, key, &v2, &v1).is_err());
        // the right file, but not newer than what runs
        assert!(verify(data, sig, key, &v2, &v2).is_err());
        // the release key did not sign it
        assert!(verify(data, sig, PUBLIC_KEY, &v2, &v1).is_err());
    }

    #[test]
    fn rejects_bad_signatures() {
        assert!(verify(b"data", "not a signature", PUBLIC_KEY, &Version::new(9, 0, 0), &Version::new(1, 0, 0)).is_err());
    }
}
