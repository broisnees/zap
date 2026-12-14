//! Self-update: find the newest release, download it, verify it and swap the
//! running binary for it in one atomic step.
//!
//! Also hosts the passive "a new version is available" notice, which never
//! blocks a command on the network: the check runs concurrently with the
//! command and its answer is cached for the next run.

use anyhow::{bail, Context, Result};
use colored::Colorize;
use semver::Version;
use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::download::{self, Checksum, DownloadItem};

const REPO: &str = "broisnees/zap";
const CHECK_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);

#[derive(Debug, Clone, Deserialize)]
pub struct Asset {
    pub name: String,
    pub browser_download_url: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ReleaseInfo {
    pub tag_name: String,
    pub html_url: String,
    #[serde(default)]
    pub assets: Vec<Asset>,
}

impl ReleaseInfo {
    fn asset_url(&self, name: &str) -> String {
        self.assets
            .iter()
            .find(|a| a.name == name)
            .map(|a| a.browser_download_url.clone())
            .unwrap_or_else(|| {
                format!("https://github.com/{REPO}/releases/download/{}/{name}", self.tag_name)
            })
    }

    fn has_asset_list(&self) -> bool {
        !self.assets.is_empty()
    }
}

pub fn current_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

/// Rust target triple of this build, matching the release asset names.
pub fn target_triple() -> Option<&'static str> {
    let triple = match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => "x86_64-unknown-linux-gnu",
        ("linux", "aarch64") => "aarch64-unknown-linux-gnu",
        ("macos", "x86_64") => "x86_64-apple-darwin",
        ("macos", "aarch64") => "aarch64-apple-darwin",
        ("windows", "x86_64") => "x86_64-pc-windows-msvc",
        ("freebsd", "x86_64") => "x86_64-unknown-freebsd",
        _ => return None,
    };
    Some(triple)
}

fn asset_name(triple: &str) -> String {
    if cfg!(windows) {
        format!("zap-{triple}.zip")
    } else {
        format!("zap-{triple}.tar.gz")
    }
}

fn api_client(timeout: Duration) -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent(concat!("zap/", env!("CARGO_PKG_VERSION"), " (self-update)"))
        .connect_timeout(Duration::from_secs(3).min(timeout))
        .timeout(timeout)
        .build()
        .context("Failed to create HTTP client")
}

/// Latest published release. Uses the GitHub API (optionally authenticated
/// with `GITHUB_TOKEN`/`GH_TOKEN` to dodge the 60 req/h anonymous limit) and
/// falls back to following the `releases/latest` redirect, which isn't
/// rate-limited.
pub async fn latest_release(timeout: Duration) -> Result<ReleaseInfo> {
    let client = api_client(timeout)?;

    let mut req = client
        .get(format!("https://api.github.com/repos/{REPO}/releases/latest"))
        .header("Accept", "application/vnd.github+json");
    if let Ok(token) = std::env::var("GITHUB_TOKEN").or_else(|_| std::env::var("GH_TOKEN")) {
        if !token.trim().is_empty() {
            req = req.bearer_auth(token.trim());
        }
    }

    let api_err = match req.send().await {
        Ok(resp) if resp.status().is_success() => {
            return resp.json().await.context("Failed to parse release metadata");
        }
        Ok(resp) => anyhow::anyhow!("GitHub API returned {}", resp.status()),
        Err(e) => anyhow::anyhow!(e),
    };

    // Fallback: github.com/<repo>/releases/latest redirects to /releases/tag/<tag>.
    let resp = client
        .get(format!("https://github.com/{REPO}/releases/latest"))
        .send()
        .await
        .with_context(|| format!("Could not reach GitHub ({api_err})"))?;
    let final_url = resp.url().clone();
    let tag = final_url
        .path_segments()
        .and_then(|mut s| s.next_back().map(str::to_string))
        .filter(|t| !t.is_empty() && t != "latest" && t != "releases")
        .with_context(|| format!("Could not determine the latest release ({api_err})"))?;
    Ok(ReleaseInfo {
        html_url: final_url.to_string(),
        tag_name: tag,
        assets: Vec::new(),
    })
}

fn normalize(version: &str) -> Option<Version> {
    Version::parse(version.trim().trim_start_matches('v')).ok()
}

pub fn is_newer(latest: &str, current: &str) -> bool {
    match (normalize(latest), normalize(current)) {
        (Some(latest), Some(current)) => latest > current,
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// zap self-update
// ---------------------------------------------------------------------------

pub struct SelfUpdateOptions {
    /// Only report whether an update exists.
    pub check_only: bool,
    /// Reinstall even when already on the latest version.
    pub force: bool,
}

pub async fn run_self_update(opts: SelfUpdateOptions) -> Result<()> {
    cleanup_leftovers();

    let current = current_version();
    println!("{} checking for a newer zap (you have v{current})…", "→".magenta().bold());
    let release = latest_release(Duration::from_secs(15)).await?;
    let latest = release.tag_name.trim_start_matches('v').to_string();
    remember_latest(&release.tag_name);

    let newer = is_newer(&release.tag_name, current);
    if !newer && !opts.force {
        println!("{} zap v{current} is the latest version", "✓".green().bold());
        return Ok(());
    }
    if opts.check_only {
        println!(
            "{} zap v{latest} is available (you have v{current})",
            "↑".yellow().bold()
        );
        println!("  release notes: {}", release.html_url.bright_black());
        println!("  run {} to install it", "zap self-update".cyan());
        return Ok(());
    }

    let exe = current_exe()?;
    refuse_managed_install(&exe)?;

    let triple = target_triple().with_context(|| {
        format!(
            "No prebuilt zap for {}-{}. Build from source: cargo install --git https://github.com/{REPO} --force",
            std::env::consts::OS,
            std::env::consts::ARCH
        )
    })?;
    let asset = asset_name(triple);

    let work = private_temp_dir()?;
    let _guard = RemoveOnDrop(work.clone());

    // Checksum first (tiny), so the archive download can verify while streaming.
    let checksum = fetch_checksum(&release, &asset).await?;
    if checksum.is_none() {
        println!(
            "  {} no published checksum for {asset}; relying on HTTPS only",
            "!".yellow()
        );
    }

    let client = download::client()?;
    let archive = work.join(&asset);
    let outcome = download::download_all(
        &client,
        vec![DownloadItem {
            url: release.asset_url(&asset),
            dest: archive.clone(),
            size: None,
            checksum: checksum.clone(),
        }],
        1,
        &format!("zap v{latest}"),
    )
    .await;
    if let Some(Err(e)) = outcome.into_iter().next().map(|o| o.result) {
        if !release.has_asset_list() || release.assets.iter().all(|a| a.name != asset) {
            bail!(
                "v{latest} has no build for {triple} ({e}).\nBuild from source: cargo install --git https://github.com/{REPO} --force"
            );
        }
        return Err(e.context("Download failed"));
    }
    if checksum.is_some() {
        println!("  {} checksum verified", "✓".green());
    }

    let new_bin = extract_binary(&archive, &work)?;
    verify_runs(&new_bin, &latest)?;
    replace_exe(&new_bin, &exe)?;

    println!(
        "{} updated zap v{current} → v{latest}  {}",
        "✓".green().bold(),
        exe.display().to_string().bright_black()
    );
    Ok(())
}

/// The running executable, with symlinks resolved so we replace the real file
/// (e.g. ~/.local/bin/zap → /opt/zap/zap replaces /opt/zap/zap).
fn current_exe() -> Result<PathBuf> {
    let exe = std::env::current_exe().context("Cannot locate the running zap binary")?;
    Ok(std::fs::canonicalize(&exe).unwrap_or(exe))
}

/// Binaries owned by another package manager must be updated through it, or
/// that manager's database goes stale (and may "repair" us back).
fn refuse_managed_install(exe: &Path) -> Result<()> {
    let p = exe.to_string_lossy();
    let manager = if p.contains("/Cellar/") || p.contains("/homebrew/") {
        Some("brew upgrade zap")
    } else if p.starts_with("/nix/store/") {
        Some("your Nix configuration")
    } else if p.starts_with("/usr/bin/") || p.starts_with("/bin/") {
        Some("your system package manager")
    } else {
        None
    };
    if let Some(how) = manager {
        bail!(
            "{} is managed by another package manager; update it with {how}.",
            exe.display()
        );
    }
    Ok(())
}

/// `Ok(None)` only when the release genuinely publishes no checksum file.
/// A checksum file that exists but can't be fetched, or doesn't list our
/// asset, is an error: never silently downgrade to "no verification".
async fn fetch_checksum(release: &ReleaseInfo, asset: &str) -> Result<Option<Checksum>> {
    let listed = release.assets.iter().any(|a| a.name == "checksums.txt");
    if release.has_asset_list() && !listed {
        return Ok(None);
    }
    let client = api_client(Duration::from_secs(20))?;
    let resp = client
        .get(release.asset_url("checksums.txt"))
        .send()
        .await
        .context("Could not download checksums.txt")?;
    if resp.status() == reqwest::StatusCode::NOT_FOUND && !listed {
        return Ok(None);
    }
    if !resp.status().is_success() {
        bail!("Could not download checksums.txt ({})", resp.status());
    }
    let body = resp.text().await.context("Could not read checksums.txt")?;
    match parse_checksums(&body, asset) {
        Some(h) => Ok(Some(Checksum::Sha256(h))),
        None => bail!("checksums.txt has no entry for {asset}; refusing to install an unverified binary"),
    }
}

/// A fresh, private (0700) temp directory with an unpredictable name, created
/// exclusively — another local user can't pre-create or swap files in it.
fn private_temp_dir() -> Result<PathBuf> {
    crate::backend::util::private_temp_dir("zap-update")
}

/// Find `asset` in a `sha256sum`-style file. Release CI writes paths like
/// `./zap-x86_64-unknown-linux-gnu/zap-x86_64-unknown-linux-gnu.tar.gz`, so
/// match on the file name.
pub fn parse_checksums(body: &str, asset: &str) -> Option<String> {
    body.lines().find_map(|line| {
        let mut parts = line.split_whitespace();
        let hash = parts.next()?;
        let path = parts.next()?.trim_start_matches('*');
        let name = path.rsplit(['/', '\\']).next()?;
        (name == asset && hash.len() == 64 && hash.chars().all(|c| c.is_ascii_hexdigit()))
            .then(|| hash.to_ascii_lowercase())
    })
}

fn binary_name() -> &'static str {
    if cfg!(windows) {
        "zap.exe"
    } else {
        "zap"
    }
}

fn extract_binary(archive: &Path, work: &Path) -> Result<PathBuf> {
    let out_dir = work.join("extract");
    std::fs::create_dir_all(&out_dir)?;
    let target = out_dir.join(binary_name());

    if archive.extension().is_some_and(|e| e == "zip") {
        // Windows 10+ ships bsdtar as tar.exe, which reads zip files.
        let status = std::process::Command::new("tar")
            .arg("-xf")
            .arg(archive)
            .arg("-C")
            .arg(&out_dir)
            .status()
            .context("Failed to run tar to extract the update")?;
        if !status.success() {
            bail!("Failed to extract {}", archive.display());
        }
    } else {
        let file = std::fs::File::open(archive)?;
        let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(file));
        let mut found = false;
        for entry in tar.entries().context("Corrupt update archive")? {
            let mut entry = entry?;
            let path = entry.path()?.into_owned();
            if path.file_name().is_some_and(|n| n == binary_name()) && entry.header().entry_type().is_file() {
                entry.unpack(&target)?;
                found = true;
                break;
            }
        }
        if !found {
            bail!("The update archive does not contain a zap binary");
        }
    }

    if !target.is_file() {
        bail!("The update archive does not contain {}", binary_name());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755))?;
    }
    Ok(target)
}

/// Run the new binary once before trusting it with our place on disk: catches
/// wrong-architecture or truncated binaries.
fn verify_runs(bin: &Path, expected: &str) -> Result<()> {
    let out = std::process::Command::new(bin)
        .arg("--version")
        .env("ZAP_DISABLE_UPDATE_CHECK", "1")
        .output()
        .context("The downloaded zap does not run on this system")?;
    let text = String::from_utf8_lossy(&out.stdout);
    // "zap 0.4.1" — compare the version token exactly ("0.4.10" ≠ "0.4.1").
    let reported = text.split_whitespace().nth(1).unwrap_or("").trim_start_matches('v');
    if !out.status.success() || reported != expected {
        bail!(
            "The downloaded zap reported {:?}, expected v{expected}; keeping the current version",
            text.trim()
        );
    }
    Ok(())
}

/// Swap `new` into `exe`'s place without ever leaving `exe` missing or
/// half-written.
fn replace_exe(new: &Path, exe: &Path) -> Result<()> {
    let dir = exe.parent().context("zap binary has no parent directory")?;
    let staged = dir.join(format!(".{}.new-{}", binary_name(), std::process::id()));

    match stage_and_swap(new, &staged, exe) {
        Ok(()) => Ok(()),
        Err(e) if is_permission_denied(&e) => {
            let _ = std::fs::remove_file(&staged);
            replace_exe_with_sudo(new, exe)
        }
        Err(e) => {
            let _ = std::fs::remove_file(&staged);
            Err(e)
        }
    }
}

fn is_permission_denied(e: &anyhow::Error) -> bool {
    e.chain().any(|c| {
        c.downcast_ref::<std::io::Error>()
            .is_some_and(|io| io.kind() == std::io::ErrorKind::PermissionDenied)
    })
}

#[cfg(unix)]
fn stage_and_swap(new: &Path, staged: &Path, exe: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    // Copy next to the target first: rename() is only atomic within one
    // filesystem, and /tmp is often a different one.
    std::fs::copy(new, staged).context("Failed to stage the new binary")?;
    std::fs::set_permissions(staged, std::fs::Permissions::from_mode(0o755))?;
    // Atomic: anyone running `zap` sees either the old or the new file. The
    // running process keeps its (now unlinked) old inode until it exits.
    std::fs::rename(staged, exe).context("Failed to replace the zap binary")?;
    Ok(())
}

#[cfg(windows)]
fn stage_and_swap(new: &Path, staged: &Path, exe: &Path) -> Result<()> {
    // Windows can't overwrite a running .exe, but it can rename it. Move the
    // old one aside (deleted on the next run) and put the new one in place.
    std::fs::copy(new, staged).context("Failed to stage the new binary")?;
    let old = exe.with_extension("exe.old");
    let _ = std::fs::remove_file(&old);
    std::fs::rename(exe, &old).context("Failed to move the old zap.exe aside")?;
    if let Err(e) = std::fs::rename(staged, exe) {
        let _ = std::fs::rename(&old, exe); // roll back
        return Err(e).context("Failed to install the new zap.exe");
    }
    Ok(())
}

#[cfg(unix)]
fn replace_exe_with_sudo(new: &Path, exe: &Path) -> Result<()> {
    println!(
        "  {} {} is not writable by you; using sudo",
        "!".yellow(),
        exe.parent().unwrap_or(exe).display()
    );
    let staged = exe.with_file_name(format!(".zap.new-{}", std::process::id()));
    let (new_s, staged_s, exe_s) = (
        new.to_string_lossy().to_string(),
        staged.to_string_lossy().to_string(),
        exe.to_string_lossy().to_string(),
    );
    let ok = crate::backend::sudo::run_sudo(&["install", "-m", "755", &new_s, &staged_s])?
        .success()
        && crate::backend::sudo::run_sudo(&["mv", "-f", &staged_s, &exe_s])?.success();
    if !ok {
        let _ = crate::backend::sudo::run_sudo(&["rm", "-f", &staged_s]);
        bail!("Failed to replace {} (sudo)", exe.display());
    }
    Ok(())
}

#[cfg(windows)]
fn replace_exe_with_sudo(_new: &Path, exe: &Path) -> Result<()> {
    bail!(
        "No permission to replace {}. Re-run `zap self-update` from an elevated (Administrator) terminal.",
        exe.display()
    )
}

/// Remove debris from an earlier update: the renamed-aside `zap.exe.old` on
/// Windows and any staged file left by an interrupted swap.
pub fn cleanup_leftovers() {
    let Ok(exe) = current_exe() else { return };
    #[cfg(windows)]
    {
        let _ = std::fs::remove_file(exe.with_extension("exe.old"));
    }
    if let Some(dir) = exe.parent() {
        let prefix = format!(".{}.new-", binary_name());
        if let Ok(entries) = std::fs::read_dir(dir) {
            for e in entries.flatten() {
                if e.file_name().to_string_lossy().starts_with(&prefix) {
                    let _ = std::fs::remove_file(e.path());
                }
            }
        }
    }
}

struct RemoveOnDrop(PathBuf);
impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

// ---------------------------------------------------------------------------
// Passive "update available" notice
// ---------------------------------------------------------------------------

fn cache_dir() -> Option<PathBuf> {
    directories::ProjectDirs::from("com", "zap", "zap").map(|d| d.cache_dir().to_path_buf())
}

fn latest_file() -> Option<PathBuf> {
    cache_dir().map(|d| d.join("latest-version"))
}

fn notified_file() -> Option<PathBuf> {
    cache_dir().map(|d| d.join("update-notified"))
}

fn older_than(path: &Path, age: Duration) -> bool {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .map(|t| t.elapsed().map_or(true, |e| e >= age))
        .unwrap_or(true)
}

fn remember_latest(tag: &str) {
    if let Some(f) = latest_file() {
        if let Some(dir) = f.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(f, tag.trim());
    }
}

pub fn checks_disabled() -> bool {
    std::env::var_os("ZAP_DISABLE_UPDATE_CHECK").is_some() || std::env::var_os("CI").is_some()
}

/// Start a background refresh of the cached latest version if the last one is
/// older than a day. Returns immediately; the command never waits on GitHub.
pub fn spawn_background_check() -> Option<tokio::task::JoinHandle<()>> {
    if checks_disabled() {
        return None;
    }
    let file = latest_file()?;
    if !older_than(&file, CHECK_INTERVAL) {
        return None;
    }
    // Record the attempt up front: if this check doesn't finish before the
    // command does (slow/blocked network), the next runs won't all retry and
    // wait again — at most one attempt per hour.
    let attempted = cache_dir()?.join("update-attempted");
    if !older_than(&attempted, Duration::from_secs(60 * 60)) {
        return None;
    }
    if let Some(dir) = attempted.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(&attempted, b"");
    Some(tokio::spawn(async move {
        match latest_release(Duration::from_secs(5)).await {
            Ok(r) => remember_latest(&r.tag_name),
            // Offline / rate-limited: keep the old answer but reset the clock
            // so we don't retry on every single run.
            Err(_) => {
                let old = std::fs::read_to_string(&file).unwrap_or_default();
                if let Some(dir) = file.parent() {
                    let _ = std::fs::create_dir_all(dir);
                }
                let _ = std::fs::write(&file, old);
            }
        }
    }))
}

/// Called once a command has finished: give an in-flight check a brief chance
/// to land (at most once a day, at most 800 ms), then print a one-line notice
/// if a newer release is known. Prints at most once per day.
pub async fn finish_background_check(handle: Option<tokio::task::JoinHandle<()>>) {
    if let Some(h) = handle {
        let _ = tokio::time::timeout(Duration::from_millis(800), h).await;
    }
    if checks_disabled() || !std::io::IsTerminal::is_terminal(&std::io::stderr()) {
        return;
    }
    let (Some(latest_f), Some(notified_f)) = (latest_file(), notified_file()) else { return };
    let Ok(latest) = std::fs::read_to_string(&latest_f) else { return };
    let latest = latest.trim();
    if !is_newer(latest, current_version()) || !older_than(&notified_f, CHECK_INTERVAL) {
        return;
    }
    let _ = std::fs::write(&notified_f, latest);
    eprintln!();
    eprintln!(
        "{} zap {} is available (you have v{}) — run {}",
        "↑".yellow().bold(),
        latest.cyan(),
        current_version(),
        "zap self-update".cyan().bold()
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_release_tags() {
        assert!(is_newer("v0.4.0", "0.3.0"));
        assert!(!is_newer("v0.3.0", "0.3.0"));
        assert!(!is_newer("v0.2.9", "0.3.0"));
        assert!(!is_newer("garbage", "0.3.0"));
    }

    #[test]
    fn finds_checksum_by_file_name() {
        let body = "\
1111111111111111111111111111111111111111111111111111111111111111  ./zap-x86_64-apple-darwin/zap-x86_64-apple-darwin.tar.gz
ABCDEF0123456789abcdef0123456789abcdef0123456789abcdef0123456789  ./zap-x86_64-unknown-linux-gnu/zap-x86_64-unknown-linux-gnu.tar.gz
";
        assert_eq!(
            parse_checksums(body, "zap-x86_64-unknown-linux-gnu.tar.gz").as_deref(),
            Some("abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789")
        );
        assert_eq!(parse_checksums(body, "zap-aarch64-apple-darwin.tar.gz"), None);
    }

    #[test]
    fn this_platform_has_a_triple() {
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        assert_eq!(target_triple(), Some("x86_64-unknown-linux-gnu"));
    }

    #[test]
    fn package_managed_paths_are_refused() {
        assert!(refuse_managed_install(Path::new("/usr/bin/zap")).is_err());
        assert!(refuse_managed_install(Path::new("/opt/homebrew/Cellar/zap/0.3.0/bin/zap")).is_err());
        assert!(refuse_managed_install(Path::new("/home/u/.local/bin/zap")).is_ok());
    }
}
