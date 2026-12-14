use anyhow::{Context, Result};
use async_trait::async_trait;
use std::collections::HashSet;
use std::process::{Command, Stdio};

use super::sudo;
use super::util::{self, command_exists};
use super::{InstallResult, Package, PackageExtra, PackageManager};

/// pkg package manager backend for FreeBSD
pub struct PkgBackend;

impl PkgBackend {
    pub fn new() -> Result<Self> {
        if !command_exists("pkg") {
            anyhow::bail!("pkg is not available on this system");
        }
        Ok(Self)
    }

    fn parse_pkg_search(&self, output: &str) -> Vec<Package> {
        let mut packages = vec![];

        for line in output.lines() {
            if line.is_empty() {
                continue;
            }

            // Format: "name-version    Description here"
            // or with -o: "origin: name-version Description"
            let parts: Vec<&str> = line.splitn(2, char::is_whitespace).collect();
            if !parts.is_empty() {
                let name_version = parts[0].trim();
                let description = parts.get(1).map(|s| s.trim().to_string());

                // Split name-version (version is usually after last hyphen with numbers)
                if let Some(idx) = name_version.rfind('-') {
                    let name = &name_version[..idx];
                    let version = &name_version[idx + 1..];

                    packages.push(Package {
                        name: name.to_string(),
                        version: version.to_string(),
                        description,
                        popularity: 0.0,
                        installed: false,
                        maintainer: None,
                        url: None,
                        extra: PackageExtra::default(),
                    });
                } else {
                    packages.push(Package {
                        name: name_version.to_string(),
                        version: String::new(),
                        description,
                        popularity: 0.0,
                        installed: false,
                        maintainer: None,
                        url: None,
                        extra: PackageExtra::default(),
                    });
                }
            }
        }

        packages
    }
}

#[async_trait]
impl PackageManager for PkgBackend {
    fn name(&self) -> &str {
        "pkg (FreeBSD)"
    }

    fn id(&self) -> &str {
        "pkg"
    }

    async fn search(&self, query: &str) -> Result<Vec<Package>> {
        if query.len() < 2 {
            return Ok(vec![]);
        }

        let output = Command::new("pkg")
            .args(["search", query])
            .output()
            .context("Failed to run pkg search")?;

        let stdout = String::from_utf8_lossy(&output.stdout);
        let mut packages = self.parse_pkg_search(&stdout);
        packages.truncate(30);

        // One `pkg query` for the installed set (was one `pkg info` per row).
        if !packages.is_empty() {
            let installed: HashSet<String> = self
                .list_installed()
                .unwrap_or_default()
                .into_iter()
                .map(|(name, _)| name)
                .collect();
            for pkg in &mut packages {
                pkg.installed = installed.contains(&pkg.name);
            }
        }

        Ok(packages)
    }

    async fn info(&self, packages: &[&str]) -> Result<Vec<Package>> {
        let mut results = vec![];

        for pkg_name in packages {
            // Try remote first
            let output = Command::new("pkg")
                .args(["rquery", "%n\n%v\n%c\n%w\n%m\n%L", pkg_name])
                .output();

            if let Ok(output) = output {
                if output.status.success() {
                    let stdout = String::from_utf8_lossy(&output.stdout);
                    let lines: Vec<&str> = stdout.lines().collect();
                    if lines.len() >= 4 {
                        let pkg = Package {
                            name: lines[0].to_string(),
                            version: lines[1].to_string(),
                            description: Some(lines[2].to_string()),
                            popularity: 0.0,
                            installed: self.is_installed(lines[0])?,
                            maintainer: lines.get(4).map(|s| s.to_string()),
                            url: lines.get(3).map(|s| s.to_string()),
                            extra: PackageExtra {
                                license: lines
                                    .get(5)
                                    .map(|s| vec![s.to_string()])
                                    .unwrap_or_default(),
                                ..Default::default()
                            },
                        };
                        results.push(pkg);
                        continue;
                    }
                }
            }

            // Fallback to search
            let output = Command::new("pkg")
                .args(["search", "-Q", "comment", pkg_name])
                .output()
                .context("Failed to run pkg search")?;

            if output.status.success() {
                let stdout = String::from_utf8_lossy(&output.stdout);
                let parsed = self.parse_pkg_search(&stdout);
                if let Some(pkg) = parsed.into_iter().find(|p| p.name == *pkg_name) {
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

        println!("--> Installing packages with pkg...");

        let mut args = vec!["pkg", "install", "-y"];
        args.extend(pkg_names.iter().copied());

        let status = sudo::run_sudo(&args).context("Failed to run pkg install")?;
        Ok(util::batch_results(&pkg_names, &status, "pkg install"))
    }

    fn is_installed(&self, package: &str) -> Result<bool> {
        let output = Command::new("pkg")
            .args(["info", package])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?;

        Ok(output.success())
    }

    fn list_installed(&self) -> Result<Vec<(String, String)>> {
        let output = Command::new("pkg").args(["query", "%n %v"]).output()?;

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
        println!("--> Updating package database...");
        let _ = sudo::run_sudo_output(&["pkg", "update"]);

        // The dry run exits 1 when it *would* upgrade something, so the exit
        // code is not an error signal here.
        let output = Command::new("pkg")
            .args(["upgrade", "-n"])
            .output()
            .context("Failed to check for updates")?;

        Ok(parse_upgrade_dry_run(&String::from_utf8_lossy(&output.stdout)))
    }

    async fn update(&self, packages: &[Package]) -> Result<Vec<InstallResult>> {
        let names: Vec<&str> = packages.iter().map(|p| p.name.as_str()).collect();

        println!("--> Upgrading packages with pkg...");
        let mut args = vec!["pkg", "upgrade", "-y"];
        args.extend(names.iter().copied());

        let status = sudo::run_sudo(&args).context("Failed to run pkg upgrade")?;
        let targets = if names.is_empty() { vec!["all"] } else { names };
        Ok(util::batch_results(&targets, &status, "pkg upgrade"))
    }

    async fn remove(&self, packages: &[String]) -> Result<Vec<InstallResult>> {
        if packages.is_empty() {
            return Ok(vec![]);
        }

        let mut args = vec!["pkg", "delete", "-y"];
        args.extend(packages.iter().map(String::as_str));

        let status = sudo::run_sudo(&args).context("Failed to run pkg delete")?;
        Ok(util::batch_results(packages, &status, "pkg delete"))
    }

    fn needs_root(&self) -> bool {
        true
    }
}

/// Parse the "to be UPGRADED" section of `pkg upgrade -n`:
/// `\tcurl: 8.1.0 -> 8.2.0 [FreeBSD]`. New installs (`name: ver`, no arrow)
/// and reinstalls are ignored.
fn parse_upgrade_dry_run(stdout: &str) -> Vec<Package> {
    stdout
        .lines()
        .filter_map(|line| {
            let (name, rest) = line.trim().split_once(": ")?;
            let (old, new) = rest.split_once(" -> ")?;
            let new = new.split_whitespace().next()?;
            if name.contains(char::is_whitespace) || old.trim().is_empty() {
                return None;
            }
            let mut pkg = Package::new(name, new);
            pkg.installed = true;
            pkg.extra.current_version = Some(old.trim().to_string());
            Some(pkg)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_upgrade_dry_run() {
        let out = "\
Updating FreeBSD repository catalogue...
FreeBSD repository is up to date.
All repositories are up to date.
Checking for upgrades (3 candidates): 100%
Processing candidates (3 candidates): 100%
The following 4 package(s) will be affected (of 0 checked):

New packages to be INSTALLED:
\tlibpsl: 0.21.5_1 [FreeBSD]

Installed packages to be UPGRADED:
\tcurl: 8.1.0 -> 8.2.0 [FreeBSD]
\tgit: 2.40.0 -> 2.41.0

Installed packages to be REINSTALLED:
\tpy311-pip-23.1.2 [FreeBSD] (options changed)

Number of packages to be installed: 1
Number of packages to be upgraded: 2
";
        let pkgs = parse_upgrade_dry_run(out);
        let got: Vec<(&str, &str, Option<&str>)> = pkgs
            .iter()
            .map(|p| (p.name.as_str(), p.version.as_str(), p.extra.current_version.as_deref()))
            .collect();
        assert_eq!(
            got,
            vec![("curl", "8.2.0", Some("8.1.0")), ("git", "2.41.0", Some("2.40.0"))]
        );
        assert!(pkgs.iter().all(|p| p.installed));
    }

    #[test]
    fn parses_up_to_date() {
        let out = "Updating FreeBSD repository catalogue...\nChecking for upgrades (0 candidates): 100%\nYour packages are up to date.\n";
        assert!(parse_upgrade_dry_run(out).is_empty());
    }
}
