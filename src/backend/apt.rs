use anyhow::{Context, Result};
use async_trait::async_trait;
use colored::Colorize;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use super::sudo;
use super::util::{batch_results, command_exists};
use super::{InstallResult, Package, PackageExtra, PackageManager};
use crate::download::{self, Checksum, DownloadItem};

/// Results shown per search; versions are looked up for these only.
const MAX_RESULTS: usize = 40;
const ARCHIVES_DIR: &str = "/var/cache/apt/archives";
/// How long a successful `apt-get update` by zap counts as fresh.
const LISTS_FRESH_FOR: std::time::Duration = std::time::Duration::from_secs(10 * 60);

/// APT package manager backend for Debian/Ubuntu
pub struct AptBackend;

/// `apt-cache`/`apt` with untranslated messages, so parsing works in any locale.
fn apt_cmd(program: &str) -> Command {
    let mut c = Command::new(program);
    c.env("LANGUAGE", "C").env("LC_MESSAGES", "C");
    c
}

impl AptBackend {
    pub fn new() -> Result<Self> {
        // Verify apt is available
        if !command_exists("apt") && !command_exists("apt-get") {
            anyhow::bail!("APT is not available on this system");
        }
        Ok(Self)
    }

    /// One `apt-cache policy` call for many packages → name → (installed, candidate).
    fn policy(names: &[&str]) -> HashMap<String, (Option<String>, Option<String>)> {
        if names.is_empty() {
            return HashMap::new();
        }
        let Ok(output) = apt_cmd("apt-cache").arg("policy").args(names).output() else {
            return HashMap::new();
        };
        parse_policy(&String::from_utf8_lossy(&output.stdout))
    }

    fn parse_apt_show(&self, output: &str) -> Option<Package> {
        let mut name = String::new();
        let mut version = String::new();
        let mut description = String::new();
        let mut maintainer = None;
        let mut url = None;
        let mut section = None;
        let mut priority = None;
        let mut depends = vec![];
        let mut in_description = false;

        for line in output.lines() {
            if in_description {
                if line.starts_with(' ') {
                    description.push_str(line.trim());
                    description.push('\n');
                    continue;
                }
                in_description = false;
            }

            if let Some(v) = line.strip_prefix("Package:") {
                name = v.trim().to_string();
            } else if let Some(v) = line.strip_prefix("Version:") {
                version = v.trim().to_string();
            } else if let Some(v) = line.strip_prefix("Description:") {
                description = v.trim().to_string();
                description.push('\n');
                in_description = true;
            } else if let Some(v) = line.strip_prefix("Maintainer:") {
                maintainer = Some(v.trim().to_string());
            } else if let Some(v) = line.strip_prefix("Homepage:") {
                url = Some(v.trim().to_string());
            } else if let Some(v) = line.strip_prefix("Section:") {
                section = Some(v.trim().to_string());
            } else if let Some(v) = line.strip_prefix("Priority:") {
                priority = Some(v.trim().to_string());
            } else if let Some(v) = line.strip_prefix("Depends:") {
                depends = v
                    .split(',')
                    .filter_map(|d| d.split_whitespace().next().map(str::to_string))
                    .filter(|d| !d.is_empty())
                    .collect();
            }
        }

        if name.is_empty() {
            return None;
        }

        Some(Package {
            name,
            version,
            description: Some(description.trim().to_string()).filter(|d| !d.is_empty()),
            popularity: 0.0,
            installed: false,
            maintainer,
            url,
            extra: PackageExtra {
                apt_section: section,
                apt_priority: priority,
                depends,
                ..Default::default()
            },
        })
    }

    /// Download the archives an apt operation needs, in parallel, straight
    /// into apt's cache — so apt itself finds everything already there.
    ///
    /// apt fetches over one pipelined connection per mirror; for upgrades with
    /// dozens of packages that's latency-bound. Every file we place is checked
    /// against the SHA-256 from apt's signed package index; anything we can't
    /// verify (or fail to fetch) is simply left for apt to download. Disable
    /// with `ZAP_PARALLEL_DOWNLOADS=1`.
    async fn prefetch(&self, apt_args: &[&str]) {
        let concurrency = download::concurrency();
        if concurrency <= 1 {
            return;
        }
        if let Err(e) = self.prefetch_inner(apt_args, concurrency).await {
            println!("  {} parallel download skipped: {e}", "!".yellow());
        }
    }

    async fn prefetch_inner(&self, apt_args: &[&str], concurrency: usize) -> Result<()> {
        let output = apt_cmd("apt-get")
            .args(["--print-uris", "-qq", "-y"])
            .args(apt_args)
            .stderr(Stdio::null())
            .output()
            .context("apt-get --print-uris failed")?;
        let wanted: Vec<UriLine> = parse_print_uris(&String::from_utf8_lossy(&output.stdout))
            .into_iter()
            .filter(|u| u.url.starts_with("http://") || u.url.starts_with("https://"))
            .filter(|u| !already_cached(&Path::new(ARCHIVES_DIR).join(&u.file), u.size))
            .collect();
        if wanted.len() < 2 {
            return Ok(()); // apt is just as fast for a single file
        }

        // Trusted hashes from the signed index, keyed by pool path.
        let names: Vec<&str> = wanted
            .iter()
            .filter_map(|u| u.file.split('_').next())
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        let shows = apt_cmd("apt-cache")
            .args(["show", "--no-all-versions"])
            .args(&names)
            .stderr(Stdio::null())
            .output()
            .context("apt-cache show failed")?;
        let hashes = parse_pool_hashes(&String::from_utf8_lossy(&shows.stdout));

        let staging = staging_dir()?;
        let items: Vec<DownloadItem> = wanted
            .iter()
            .filter_map(|u| {
                let path = percent_decode(url_path(&u.url));
                let (_, sha) = hashes.iter().find(|(pool, _)| path.ends_with(pool.as_str()))?;
                Some(DownloadItem {
                    url: u.url.clone(),
                    dest: staging.join(&u.file),
                    size: Some(u.size),
                    checksum: Some(Checksum::Sha256(sha.clone())),
                })
            })
            .collect();
        if items.len() < 2 {
            return Ok(());
        }

        let client = download::client()?;
        let outcomes = download::download_all(&client, items, concurrency, "fetching").await;
        let done: Vec<PathBuf> = outcomes
            .into_iter()
            .filter(|o| o.result.is_ok())
            .map(|o| o.item.dest)
            .collect();
        if done.is_empty() {
            return Ok(());
        }

        let moved = if sudo::needs_sudo() {
            let mut args: Vec<String> = vec!["cp".into(), "-t".into(), ARCHIVES_DIR.into()];
            args.extend(done.iter().map(|p| p.to_string_lossy().into_owned()));
            let refs: Vec<&str> = args.iter().map(String::as_str).collect();
            sudo::run_sudo_output(&refs).map(|o| o.status.success()).unwrap_or(false)
        } else {
            done.iter().all(|p| {
                std::fs::copy(p, Path::new(ARCHIVES_DIR).join(p.file_name().unwrap_or_default()))
                    .is_ok()
            })
        };
        for p in &done {
            let _ = std::fs::remove_file(p);
        }
        if !moved {
            anyhow::bail!("could not copy into {ARCHIVES_DIR}");
        }
        Ok(())
    }

    fn installed_state(package: &str) -> bool {
        Command::new("dpkg-query")
            .args(["-W", "-f=${db:Status-Status}", package])
            .stderr(Stdio::null())
            .output()
            .map(|o| o.status.success() && o.stdout == b"installed")
            .unwrap_or(false)
    }

    /// `apt-get update`, unless zap ran it successfully in the last few
    /// minutes (`zap outdated` then `zap update` shouldn't sync twice: it's
    /// most of the wait). `ZAP_APT_REFRESH=1` forces a refresh.
    fn refresh_lists(&self) {
        let stamp = staging_dir().ok().map(|d| d.join("lists-refreshed"));
        let fresh = stamp.as_ref().and_then(|s| std::fs::metadata(s).ok()?.modified().ok()?.elapsed().ok());
        if std::env::var_os("ZAP_APT_REFRESH").is_none() {
            if let Some(age) = fresh.filter(|a| *a < LISTS_FRESH_FOR) {
                println!(
                    "{} package lists refreshed {}s ago",
                    "·".bright_black(),
                    age.as_secs()
                );
                return;
            }
        }
        print!("{} refreshing package lists… ", "→".magenta().bold());
        let _ = std::io::Write::flush(&mut std::io::stdout());
        match sudo::run_sudo_output(&["apt-get", "update", "-qq"]) {
            Ok(o) if o.status.success() => {
                if let Some(s) = &stamp {
                    let _ = std::fs::write(s, b"");
                }
                println!("{}", "done".green())
            }
            Ok(o) => {
                println!("{}", "failed".red());
                let err = String::from_utf8_lossy(&o.stderr);
                for line in err.lines().filter(|l| !l.trim().is_empty()).take(5) {
                    println!("  {}", line.bright_black());
                }
            }
            Err(e) => println!("{} ({e})", "failed".red()),
        }
    }
}

#[async_trait]
impl PackageManager for AptBackend {
    fn name(&self) -> &str {
        "APT (Debian/Ubuntu)"
    }

    fn id(&self) -> &str {
        "apt"
    }

    fn needs_root(&self) -> bool {
        true
    }

    async fn search(&self, query: &str) -> Result<Vec<Package>> {
        if query.len() < 2 {
            return Ok(vec![]);
        }

        let output = apt_cmd("apt-cache")
            .args(["search", query])
            .output()
            .context("Failed to run apt-cache search")?;

        if !output.status.success() {
            anyhow::bail!("apt-cache search failed");
        }

        // A broad query ("lib") matches 40k+ packages. Rank the cheap
        // name/description records first, keep the best few, and only then
        // ask apt for versions — in one call, not two processes per result.
        let stdout = String::from_utf8_lossy(&output.stdout);
        let mut packages = crate::search::rank(query, parse_apt_cache_search(&stdout));
        packages.truncate(MAX_RESULTS);

        let names: Vec<&str> = packages.iter().map(|p| p.name.as_str()).collect();
        let policy = Self::policy(&names);
        for pkg in &mut packages {
            if let Some((installed, candidate)) = policy.get(&pkg.name) {
                pkg.installed = installed.is_some();
                pkg.version = candidate
                    .clone()
                    .or_else(|| installed.clone())
                    .unwrap_or_default();
            }
        }

        Ok(packages)
    }

    async fn info(&self, packages: &[&str]) -> Result<Vec<Package>> {
        let mut results = vec![];

        for pkg_name in packages {
            let output = apt_cmd("apt-cache")
                .args(["show", "--no-all-versions", pkg_name])
                .stderr(Stdio::null())
                .output()
                .context("Failed to run apt-cache show")?;

            if output.status.success() {
                let stdout = String::from_utf8_lossy(&output.stdout);
                if let Some(mut pkg) = self.parse_apt_show(&stdout) {
                    pkg.installed = Self::installed_state(&pkg.name);
                    results.push(pkg);
                }
            }
        }

        Ok(results)
    }

    async fn install(&self, packages: &[Package]) -> Result<Vec<InstallResult>> {
        let pkg_names: Vec<&str> = packages.iter().map(|p| p.name.as_str()).collect();
        if pkg_names.is_empty() {
            return Ok(vec![]);
        }

        let mut plan = vec!["install"];
        plan.extend(pkg_names.iter().copied());
        self.prefetch(&plan).await;

        let mut args = vec!["apt-get", "install", "-y"];
        args.extend(pkg_names.iter().copied());
        let status = sudo::run_sudo(&args).context("Failed to run apt-get install")?;
        Ok(batch_results(&pkg_names, &status, "apt install"))
    }

    async fn update(&self, packages: &[Package]) -> Result<Vec<InstallResult>> {
        // `install --only-upgrade` upgrades exactly these packages without
        // marking them "manually installed" (plain `apt install` would, and
        // `apt autoremove` would then never clean their dependencies up).
        let names: Vec<&str> = packages.iter().map(|p| p.name.as_str()).collect();
        let plan: Vec<&str> = if names.is_empty() {
            vec!["upgrade", "--with-new-pkgs"]
        } else {
            let mut v = vec!["install", "--only-upgrade"];
            v.extend(names.iter().copied());
            v
        };
        self.prefetch(&plan).await;

        let mut args = vec!["apt-get", "-y"];
        args.extend(plan.iter().copied());
        let status = sudo::run_sudo(&args).context("Failed to run apt-get upgrade")?;
        if names.is_empty() {
            Ok(batch_results(&["all"], &status, "apt upgrade"))
        } else {
            Ok(batch_results(&names, &status, "apt upgrade"))
        }
    }

    async fn remove(&self, packages: &[String]) -> Result<Vec<InstallResult>> {
        // zap already asked; don't let apt ask again on the same terminal.
        let mut args = vec!["apt-get", "remove", "-y"];
        args.extend(packages.iter().map(String::as_str));
        let status = sudo::run_sudo(&args).context("Failed to run apt-get remove")?;
        Ok(batch_results(packages, &status, "apt remove"))
    }

    fn is_installed(&self, package: &str) -> Result<bool> {
        Ok(Self::installed_state(package))
    }

    fn list_installed(&self) -> Result<Vec<(String, String)>> {
        let output = Command::new("dpkg-query")
            .args(["-W", "-f=${db:Status-Status} ${Package} ${Version}\n"])
            .output()?;

        if !output.status.success() {
            return Ok(vec![]);
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        Ok(stdout
            .lines()
            .filter_map(|line| {
                let mut parts = line.split_whitespace();
                let (state, name, version) = (parts.next()?, parts.next()?, parts.next()?);
                (state == "installed").then(|| (name.to_string(), version.to_string()))
            })
            .collect())
    }

    async fn check_updates(&self) -> Result<Vec<Package>> {
        self.refresh_lists();

        let output = apt_cmd("apt")
            .args(["list", "--upgradable"])
            .stderr(Stdio::null())
            .output()
            .context("Failed to check for updates")?;

        Ok(parse_upgradable(&String::from_utf8_lossy(&output.stdout)))
    }
}

/// `name - description` lines from `apt-cache search`.
fn parse_apt_cache_search(output: &str) -> Vec<Package> {
    output
        .lines()
        .filter_map(|line| {
            let (name, desc) = line.split_once(" - ")?;
            let mut pkg = Package::new(name.trim(), "");
            pkg.description = Some(desc.trim().to_string());
            Some(pkg)
        })
        .collect()
}

/// `apt-cache policy a b c` → name → (installed, candidate).
fn parse_policy(output: &str) -> HashMap<String, (Option<String>, Option<String>)> {
    let mut map = HashMap::new();
    let mut current: Option<String> = None;
    let none = |v: &str| {
        let v = v.trim();
        (!v.is_empty() && v != "(none)").then(|| v.to_string())
    };
    for line in output.lines() {
        if !line.starts_with(' ') && line.ends_with(':') {
            let name = line.trim_end_matches(':').to_string();
            map.insert(name.clone(), (None, None));
            current = Some(name);
        } else if let Some(name) = &current {
            let t = line.trim();
            if let Some(v) = t.strip_prefix("Installed:") {
                if let Some(e) = map.get_mut(name) {
                    e.0 = none(v);
                }
            } else if let Some(v) = t.strip_prefix("Candidate:") {
                if let Some(e) = map.get_mut(name) {
                    e.1 = none(v);
                }
            }
        }
    }
    map
}

/// `apt list --upgradable`:
/// `bash/noble-updates 5.2.21-2ubuntu4.1 amd64 [upgradable from: 5.2.21-2ubuntu4]`
fn parse_upgradable(output: &str) -> Vec<Package> {
    output
        .lines()
        .filter(|l| l.contains('/') && l.contains("upgradable from"))
        .filter_map(|line| {
            let (name, rest) = line.split_once('/')?;
            let mut fields = rest.split_whitespace();
            let _suite = fields.next()?;
            let new_version = fields.next()?;
            let current = line
                .split("upgradable from:")
                .nth(1)
                .map(|v| v.trim().trim_end_matches(']').trim().to_string());
            let mut pkg = Package::new(name.trim(), new_version);
            pkg.installed = true;
            pkg.extra.current_version = current;
            Some(pkg)
        })
        .collect()
}

#[derive(Debug, PartialEq)]
struct UriLine {
    url: String,
    file: String,
    size: u64,
}

/// `apt-get --print-uris`: `'URL' FILE SIZE HASH`
fn parse_print_uris(output: &str) -> Vec<UriLine> {
    output
        .lines()
        .filter_map(|line| {
            let line = line.strip_prefix('\'')?;
            let (url, rest) = line.split_once('\'')?;
            let mut fields = rest.split_whitespace();
            let file = fields.next()?;
            let size = fields.next()?.parse().ok()?;
            // Never let a crafted name escape the staging/archives dirs.
            if file.contains('/') || file.starts_with('.') {
                return None;
            }
            Some(UriLine { url: url.to_string(), file: file.to_string(), size })
        })
        .collect()
}

/// `apt-cache show` records → (pool `Filename`, `SHA256`) pairs.
fn parse_pool_hashes(output: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let (mut file, mut sha) = (None::<String>, None::<String>);
    for line in output.lines().chain(std::iter::once("")) {
        if line.trim().is_empty() {
            if let (Some(f), Some(s)) = (file.take(), sha.take()) {
                out.push((f, s));
            }
            file = None;
            sha = None;
        } else if let Some(v) = line.strip_prefix("Filename:") {
            file = Some(v.trim().to_string());
        } else if let Some(v) = line.strip_prefix("SHA256:") {
            let v = v.trim().to_ascii_lowercase();
            if v.len() == 64 {
                sha = Some(v);
            }
        }
    }
    out
}

fn url_path(url: &str) -> &str {
    let after_scheme = url.split_once("://").map_or(url, |(_, r)| r);
    after_scheme.find('/').map_or("", |i| &after_scheme[i..])
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(b) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(b);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn already_cached(path: &Path, size: u64) -> bool {
    std::fs::metadata(path).map(|m| m.len() == size).unwrap_or(false)
}

fn staging_dir() -> Result<PathBuf> {
    // Per-user cache only: never a shared /tmp path another user could
    // pre-seed with symlinks (this code may run with root privileges).
    let dir = directories::ProjectDirs::from("com", "zap", "zap")
        .map(|d| d.cache_dir().join("apt"))
        .context("No home directory for zap's cache")?;
    std::fs::create_dir_all(&dir)
        .with_context(|| format!("Failed to create {}", dir.display()))?;
    Ok(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_upgradable_list() {
        let out = "Listing...\n\
dirmngr/noble-updates 2.4.4-2ubuntu17.7 amd64 [upgradable from: 2.4.4-2ubuntu17.6]\n\
libc6/noble-updates,noble-security 2.39-0ubuntu8.6 amd64 [upgradable from: 2.39-0ubuntu8.5]\n";
        let pkgs = parse_upgradable(out);
        assert_eq!(pkgs.len(), 2);
        assert_eq!(pkgs[0].name, "dirmngr");
        assert_eq!(pkgs[0].version, "2.4.4-2ubuntu17.7");
        assert_eq!(pkgs[0].extra.current_version.as_deref(), Some("2.4.4-2ubuntu17.6"));
        assert_eq!(pkgs[1].name, "libc6");
    }

    #[test]
    fn parses_policy_for_many_packages() {
        let out = "bash:\n  Installed: 5.2.21-2ubuntu4\n  Candidate: 5.2.21-2ubuntu4\n  Version table:\n *** 5.2.21-2ubuntu4 500\n\
sl:\n  Installed: (none)\n  Candidate: 5.02-1\n  Version table:\n     5.02-1 500\n";
        let p = parse_policy(out);
        assert_eq!(p["bash"].0.as_deref(), Some("5.2.21-2ubuntu4"));
        assert_eq!(p["sl"], (None, Some("5.02-1".to_string())));
    }

    #[test]
    fn parses_print_uris_and_rejects_paths() {
        let out = "'http://m/ubuntu/pool/universe/c/cowsay/cowsay_3.03%2bdfsg2-8_all.deb' cowsay_3.03+dfsg2-8_all.deb 18572 MD5Sum:e8\n\
'http://m/evil.deb' ../evil.deb 1 MD5Sum:00\n";
        let uris = parse_print_uris(out);
        assert_eq!(uris.len(), 1);
        assert_eq!(uris[0].file, "cowsay_3.03+dfsg2-8_all.deb");
        assert_eq!(uris[0].size, 18572);
        assert_eq!(
            percent_decode(url_path(&uris[0].url)),
            "/ubuntu/pool/universe/c/cowsay/cowsay_3.03+dfsg2-8_all.deb"
        );
    }

    #[test]
    fn parses_pool_hashes() {
        let sha = "a".repeat(64);
        let out = format!("Package: sl\nFilename: pool/universe/s/sl/sl_5.02-1_amd64.deb\nSize: 12708\nSHA256: {sha}\n\nPackage: x\nFilename: pool/x.deb\n");
        let h = parse_pool_hashes(&out);
        assert_eq!(h, vec![("pool/universe/s/sl/sl_5.02-1_amd64.deb".to_string(), sha)]);
    }
}

/// Manual benchmark — writes into /var/cache/apt/archives via sudo:
/// `ZAP_BENCH_PKG=gimp cargo test --release prefetch_bench -- --ignored --nocapture`
#[cfg(test)]
mod bench {
    #[tokio::test(flavor = "multi_thread")]
    #[ignore]
    async fn prefetch_bench() {
        let pkg = std::env::var("ZAP_BENCH_PKG").expect("set ZAP_BENCH_PKG");
        let t = std::time::Instant::now();
        super::AptBackend.prefetch(&["install", &pkg]).await;
        println!("PREFETCH_SECS {:.2}", t.elapsed().as_secs_f64());
    }
}
