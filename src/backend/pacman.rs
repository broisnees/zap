use anyhow::{Context, Result};
use async_trait::async_trait;
use colored::Colorize;
use std::process::{Command, Stdio};
use std::sync::Once;

use super::sudo;
use super::util::{self, command_exists};
use super::{InstallResult, Package, PackageExtra, PackageManager};

/// Pacman package manager backend for Arch Linux (official repos only)
pub struct PacmanBackend;

impl PacmanBackend {
    pub fn new() -> Result<Self> {
        if !command_exists("pacman") {
            anyhow::bail!("pacman is not available on this system");
        }
        Ok(Self)
    }

    fn parse_pacman_info(&self, output: &str) -> Option<Package> {
        let mut name = String::new();
        let mut version = String::new();
        let mut description = String::new();
        let mut url = None;
        let mut depends = vec![];
        let mut license = vec![];

        for line in output.lines() {
            if let Some((key, value)) = line.split_once(':') {
                let key = key.trim();
                let value = value.trim();

                match key {
                    "Name" => name = value.to_string(),
                    "Version" => version = value.to_string(),
                    "Description" => description = value.to_string(),
                    "URL" => {
                        if !value.is_empty() && value != "None" {
                            url = Some(value.to_string());
                        }
                    }
                    "Licenses" => {
                        license = value.split_whitespace().map(|s| s.to_string()).collect();
                    }
                    "Depends On"
                        if value != "None" => {
                            depends = value
                                .split_whitespace()
                                .map(|s| s.split('>').next().unwrap_or(s))
                                .map(|s| s.split('<').next().unwrap_or(s))
                                .map(|s| s.split('=').next().unwrap_or(s))
                                .map(|s| s.to_string())
                                .collect();
                        }
                    _ => {}
                }
            }
        }

        if name.is_empty() {
            return None;
        }

        Some(Package {
            name,
            version,
            description: if description.is_empty() {
                None
            } else {
                Some(description)
            },
            popularity: 0.0,
            installed: false,
            maintainer: None,
            url,
            extra: PackageExtra {
                depends,
                license,
                ..Default::default()
            },
        })
    }
}

#[async_trait]
impl PackageManager for PacmanBackend {
    fn name(&self) -> &str {
        "pacman (Arch Linux)"
    }

    fn id(&self) -> &str {
        "pacman"
    }

    async fn search(&self, query: &str) -> Result<Vec<Package>> {
        if query.len() < 2 {
            return Ok(vec![]);
        }

        let output = Command::new("pacman")
            .args(["-Ss", query])
            .output()
            .context("Failed to run pacman -Ss")?;

        let stdout = String::from_utf8_lossy(&output.stdout);
        let mut packages = parse_pacman_search(&stdout);
        packages.truncate(30);

        Ok(packages)
    }

    async fn info(&self, packages: &[&str]) -> Result<Vec<Package>> {
        let mut results = vec![];

        for pkg_name in packages {
            let output = Command::new("pacman")
                .args(["-Si", pkg_name])
                .output()
                .context("Failed to run pacman -Si")?;

            if output.status.success() {
                let stdout = String::from_utf8_lossy(&output.stdout);
                if let Some(mut pkg) = self.parse_pacman_info(&stdout) {
                    pkg.installed = self.is_installed(&pkg.name)?;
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

        println!("--> Installing packages with pacman...");
        parallel_downloads_hint();

        let mut args = vec!["pacman", "-S", "--noconfirm", "--needed"];
        args.extend(pkg_names.iter().copied());

        let status = sudo::run_sudo(&args).context("Failed to run pacman -S")?;
        Ok(util::batch_results(&pkg_names, &status, "pacman install"))
    }

    fn is_installed(&self, package: &str) -> Result<bool> {
        let output = Command::new("pacman")
            .args(["-Q", package])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?;

        Ok(output.success())
    }

    fn list_installed(&self) -> Result<Vec<(String, String)>> {
        let output = Command::new("pacman")
            .args(["-Qn"]) // Native packages only (not AUR)
            .output()?;

        if !output.status.success() {
            return Ok(vec![]);
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        Ok(stdout
            .lines()
            .filter_map(|line| {
                let parts: Vec<_> = line.split_whitespace().collect();
                if parts.len() >= 2 {
                    Some((parts[0].to_string(), parts[1].to_string()))
                } else {
                    None
                }
            })
            .collect())
    }

    async fn check_updates(&self) -> Result<Vec<Package>> {
        Ok(repo_updates())
    }

    async fn update(&self, packages: &[Package]) -> Result<Vec<InstallResult>> {
        // Arch does not support partial upgrades: `pacman -S foo` after a sync
        // can pull a foo built against newer libraries than the rest of the
        // system. Always upgrade everything.
        if !packages.is_empty() {
            println!(
                "{}",
                "note: pacman always upgrades the whole system (-Syu); partial upgrades are unsupported on Arch."
                    .dimmed()
            );
        }
        println!("--> Upgrading system with pacman -Syu...");
        parallel_downloads_hint();

        let status = sudo::run_sudo(&["pacman", "-Syu", "--noconfirm"])
            .context("Failed to run pacman -Syu")?;

        let names: Vec<&str> = packages.iter().map(|p| p.name.as_str()).collect();
        let targets = if names.is_empty() { vec!["all"] } else { names };
        Ok(util::batch_results(&targets, &status, "pacman -Syu"))
    }

    async fn remove(&self, packages: &[String]) -> Result<Vec<InstallResult>> {
        if packages.is_empty() {
            return Ok(vec![]);
        }

        // -s also drops dependencies nothing else needs anymore.
        let mut args = vec!["pacman", "-Rs", "--noconfirm"];
        args.extend(packages.iter().map(String::as_str));

        let status = sudo::run_sudo(&args).context("Failed to run pacman -Rs")?;
        Ok(util::batch_results(packages, &status, "pacman remove"))
    }

    fn needs_root(&self) -> bool {
        true
    }
}

/// Print, once per run, a tip to enable parallel downloads when
/// /etc/pacman.conf leaves `ParallelDownloads` commented out (the file is
/// never edited).
fn parallel_downloads_hint() {
    static HINT: Once = Once::new();
    HINT.call_once(|| {
        let Ok(conf) = std::fs::read_to_string("/etc/pacman.conf") else {
            return;
        };
        if !has_parallel_downloads(&conf) {
            println!(
                "{}",
                "tip: set `ParallelDownloads = 10` under [options] in /etc/pacman.conf for faster downloads"
                    .dimmed()
            );
        }
    });
}

/// True when pacman.conf has an uncommented `ParallelDownloads` option.
fn has_parallel_downloads(conf: &str) -> bool {
    conf.lines().any(|line| {
        let line = line.trim_start();
        line.strip_prefix("ParallelDownloads")
            .is_some_and(|rest| rest.trim_start().starts_with('='))
    })
}

/// Pending repo upgrades without touching the system's sync databases.
///
/// `pacman -Sy` on its own followed by a later `pacman -S foo` is a partial
/// upgrade, which Arch does not support. So: `checkupdates` (pacman-contrib)
/// if present, else sync a private copy of the databases under fakeroot,
/// else report nothing and say how to enable the check. `zap update` itself
/// always runs a full `pacman -Syu`, so updates are never missed there.
pub(crate) fn repo_updates() -> Vec<Package> {
    if command_exists("checkupdates") {
        // Exit 2 means "no updates"; stdout is empty then.
        return Command::new("checkupdates")
            .env("LC_ALL", "C")
            .stderr(Stdio::null())
            .output()
            .map(|o| parse_qu(&String::from_utf8_lossy(&o.stdout)))
            .unwrap_or_default();
    }
    if command_exists("fakeroot") {
        match private_db_updates() {
            Ok(pkgs) => return pkgs,
            Err(e) => eprintln!("{} could not check repo updates: {e:#}", "warning:".yellow()),
        }
    } else {
        eprintln!(
            "{} install pacman-contrib to list repo updates without root (zap update still upgrades everything)",
            "note:".cyan()
        );
    }
    Vec::new()
}

/// What `checkupdates` does: copy the sync DBs into a private dbpath, link
/// the real local DB, refresh the copy, and ask `-Qu` against it.
fn private_db_updates() -> Result<Vec<Package>> {
    const DBPATH: &str = "/var/lib/pacman";
    let dir = util::private_temp_dir("zap-pacman")?;
    let result = (|| -> Result<Vec<Package>> {
        let sync = dir.join("sync");
        std::fs::create_dir(&sync)?;
        // Seed with the current DBs so the refresh only downloads what changed.
        if let Ok(entries) = std::fs::read_dir(format!("{DBPATH}/sync")) {
            for entry in entries.flatten() {
                let _ = std::fs::copy(entry.path(), sync.join(entry.file_name()));
            }
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(format!("{DBPATH}/local"), dir.join("local"))?;
        let db = dir.to_string_lossy().to_string();
        let status = Command::new("fakeroot")
            .args(["--", "pacman", "-Sy", "--dbpath", &db, "--logfile", "/dev/null"])
            .env("LC_ALL", "C")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .context("failed to run fakeroot pacman -Sy")?;
        if !status.success() {
            anyhow::bail!("pacman -Sy on a private database failed");
        }
        let out = Command::new("pacman")
            .args(["-Qu", "--dbpath", &db])
            .env("LC_ALL", "C")
            .output()
            .context("failed to run pacman -Qu")?;
        Ok(parse_qu(&String::from_utf8_lossy(&out.stdout)))
    })();
    let _ = std::fs::remove_dir_all(&dir);
    result
}

/// Parse `checkupdates` / `pacman -Qu` lines: `name old -> new [ignored]`.
fn parse_qu(stdout: &str) -> Vec<Package> {
    stdout
        .lines()
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            let (name, old, arrow, new) =
                (parts.next()?, parts.next()?, parts.next()?, parts.next()?);
            if arrow != "->" {
                return None;
            }
            let mut pkg = Package::new(name, new);
            pkg.installed = true;
            pkg.extra.current_version = Some(old.to_string());
            Some(pkg)
        })
        .collect()
}

/// Parse `pacman -Ss` output. Installed state comes from the `[installed]`
/// marker pacman prints itself (was one `pacman -Q` per result).
fn parse_pacman_search(output: &str) -> Vec<Package> {
    let mut packages: Vec<Package> = vec![];

    for line in output.lines() {
        if line.starts_with("    ") {
            // Description line (continuation)
            if let Some(pkg) = packages.last_mut() {
                let desc = pkg.description.get_or_insert_with(String::new);
                desc.push_str(line.trim());
            }
            continue;
        }
        if line.is_empty() {
            continue;
        }

        // Parse: repo/name version [(groups)] [installed[: version]]
        // Example: "extra/vim 9.0.1234-1 [installed]"
        let parts: Vec<&str> = line.split_whitespace().collect();
        let Some((repo, name)) = parts.first().and_then(|rn| rn.split_once('/')) else {
            continue;
        };
        let installed = line.contains("[installed]") || line.contains("[installed:");

        packages.push(Package {
            name: name.to_string(),
            version: parts.get(1).unwrap_or(&"").to_string(),
            description: None,
            popularity: 0.0,
            installed,
            maintainer: None,
            url: None,
            extra: PackageExtra {
                apt_section: Some(repo.to_string()), // Reuse apt_section for repo
                ..Default::default()
            },
        });
    }

    packages
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_checkupdates() {
        let out = "\
linux 6.11.9.arch1-1 -> 6.12.4.arch1-1
python-urllib3 2.2.3-1 -> 2.2.3-2
vim 9.1.0866-1 -> 9.1.0920-1 [ignored]
";
        let pkgs = parse_qu(out);
        let got: Vec<(&str, &str, Option<&str>)> = pkgs
            .iter()
            .map(|p| (p.name.as_str(), p.version.as_str(), p.extra.current_version.as_deref()))
            .collect();
        assert_eq!(
            got,
            vec![
                ("linux", "6.12.4.arch1-1", Some("6.11.9.arch1-1")),
                ("python-urllib3", "2.2.3-2", Some("2.2.3-1")),
                ("vim", "9.1.0920-1", Some("9.1.0866-1")),
            ]
        );
        assert!(pkgs.iter().all(|p| p.installed));
        assert!(parse_qu("").is_empty());
        assert!(parse_qu("error: failed to synchronize\n").is_empty());
    }

    #[test]
    fn parses_search_installed_markers() {
        let out = "\
extra/vim 9.1.0920-1 [installed]
    Vi Improved, a highly configurable, improved version of the vi text editor
extra/neovim 0.10.2-1 [installed: 0.10.1-1]
    Fork of Vim aiming to improve user experience
extra/gvim 9.1.0920-1 (xorg-apps)
    Vi Improved, with GTK3 GUI
";
        let pkgs = parse_pacman_search(out);
        assert_eq!(pkgs.len(), 3);
        assert_eq!(pkgs[0].name, "vim");
        assert_eq!(pkgs[0].version, "9.1.0920-1");
        assert!(pkgs[0].installed);
        assert!(pkgs[1].installed);
        assert!(!pkgs[2].installed);
        assert_eq!(pkgs[2].extra.apt_section.as_deref(), Some("extra"));
        assert_eq!(pkgs[2].description.as_deref(), Some("Vi Improved, with GTK3 GUI"));
    }

    #[test]
    fn detects_parallel_downloads() {
        assert!(!has_parallel_downloads("[options]\n#ParallelDownloads = 5\n"));
        assert!(has_parallel_downloads("[options]\nParallelDownloads = 5\n"));
        assert!(has_parallel_downloads("[options]\n  ParallelDownloads=10\n"));
        assert!(!has_parallel_downloads("[options]\nColor\n"));
    }
}
