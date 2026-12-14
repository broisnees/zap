use anyhow::{Context, Result};
use async_trait::async_trait;
use std::collections::{HashMap, HashSet};
use std::process::{Command, Stdio};

use super::sudo;
use super::util::{self, command_exists};
use super::{InstallResult, Package, PackageExtra, PackageManager};

/// Snap package manager backend
pub struct SnapBackend;

impl SnapBackend {
    pub fn new() -> Result<Self> {
        if !command_exists("snap") {
            anyhow::bail!("Snap is not available on this system");
        }
        Ok(Self)
    }

    fn parse_snap_find(&self, output: &str) -> Vec<Package> {
        let mut packages = vec![];

        for line in output.lines() {
            // Skip header
            if line.starts_with("Name") || line.is_empty() {
                continue;
            }

            // Format: "Name  Version  Publisher  Notes  Summary"
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() >= 5 {
                let name = parts[0].to_string();
                let version = parts[1].to_string();
                let maintainer = Some(parts[2].to_string());
                // Summary is everything after Notes
                let summary = parts[4..].join(" ");

                packages.push(Package {
                    name,
                    version,
                    description: Some(summary),
                    popularity: 0.0,
                    installed: false,
                    maintainer,
                    url: None,
                    extra: PackageExtra::default(),
                });
            }
        }

        packages
    }

    fn parse_snap_info(&self, output: &str) -> Option<Package> {
        let mut name = String::new();
        let mut version = String::new();
        let mut description = String::new();
        let mut maintainer = None;
        let mut url = None;
        let mut in_description = false;

        for line in output.lines() {
            if in_description {
                if line.starts_with("  ") {
                    description.push(' ');
                    description.push_str(line.trim());
                    continue;
                } else if !line.contains(':') {
                    description.push(' ');
                    description.push_str(line.trim());
                    continue;
                } else {
                    in_description = false;
                }
            }

            if let Some((key, value)) = line.split_once(':') {
                let key = key.trim();
                let value = value.trim();

                match key {
                    "name" => name = value.to_string(),
                    "version" | "installed" => {
                        if version.is_empty() {
                            version = value.split_whitespace().next().unwrap_or(value).to_string();
                        }
                    }
                    "summary" => description = value.to_string(),
                    "description" => {
                        if description.is_empty() || value.len() > description.len() {
                            description = value.to_string();
                            in_description = true;
                        }
                    }
                    "publisher" => maintainer = Some(value.to_string()),
                    "store-url" | "contact" => {
                        if url.is_none() && !value.is_empty() {
                            url = Some(value.to_string());
                        }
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
                Some(description.trim().to_string())
            },
            popularity: 0.0,
            installed: false,
            maintainer,
            url,
            extra: PackageExtra::default(),
        })
    }
}

#[async_trait]
impl PackageManager for SnapBackend {
    fn name(&self) -> &str {
        "Snap"
    }

    fn id(&self) -> &str {
        "snap"
    }

    async fn search(&self, query: &str) -> Result<Vec<Package>> {
        if query.len() < 2 {
            return Ok(vec![]);
        }

        let output = Command::new("snap")
            .args(["find", query])
            .output()
            .context("Failed to run snap find")?;

        if !output.status.success() {
            return Ok(vec![]);
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        let mut packages = self.parse_snap_find(&stdout);
        packages.truncate(30);

        // One `snap list` for the installed set (was one `snap list <name>`
        // per result, before truncating).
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
            let output = Command::new("snap")
                .args(["info", pkg_name])
                .output()
                .context("Failed to run snap info")?;

            if output.status.success() {
                let stdout = String::from_utf8_lossy(&output.stdout);
                if let Some(mut pkg) = self.parse_snap_info(&stdout) {
                    pkg.installed = self.is_installed(&pkg.name)?;
                    results.push(pkg);
                }
            }
        }

        Ok(results)
    }

    async fn install(&self, packages: &[Package]) -> Result<Vec<InstallResult>> {
        let mut results = vec![];

        for pkg in packages {
            println!("--> Installing {} with snap...", pkg.name);

            let status = sudo::run_sudo(&["snap", "install", &pkg.name])
                .context("Failed to run snap install")?;

            results.push(InstallResult {
                package: pkg.name.clone(),
                success: status.success(),
                message: if status.success() {
                    None
                } else {
                    Some("snap install failed".to_string())
                },
            });
        }

        Ok(results)
    }

    fn is_installed(&self, package: &str) -> Result<bool> {
        let output = Command::new("snap")
            .args(["list", package])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?;

        Ok(output.success())
    }

    fn list_installed(&self) -> Result<Vec<(String, String)>> {
        let output = Command::new("snap").args(["list"]).output()?;

        if !output.status.success() {
            return Ok(vec![]);
        }

        Ok(parse_snap_list(&String::from_utf8_lossy(&output.stdout)))
    }

    async fn check_updates(&self) -> Result<Vec<Package>> {
        let output = Command::new("snap")
            .args(["refresh", "--list"])
            .output()
            .context("Failed to check for updates")?;

        if !output.status.success() {
            anyhow::bail!(
                "snap refresh --list failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }

        // "All snaps up to date." goes to stderr; stdout is then empty.
        let mut updates = parse_refresh_list(&String::from_utf8_lossy(&output.stdout));
        if !updates.is_empty() {
            let current: HashMap<String, String> =
                self.list_installed().unwrap_or_default().into_iter().collect();
            for pkg in &mut updates {
                pkg.extra.current_version = current.get(&pkg.name).cloned();
            }
        }
        Ok(updates)
    }

    async fn update(&self, packages: &[Package]) -> Result<Vec<InstallResult>> {
        let names: Vec<&str> = packages.iter().map(|p| p.name.as_str()).collect();

        if names.is_empty() {
            println!("--> Updating all snap packages...");
        } else {
            println!("--> Updating snap packages...");
        }
        // `snap refresh a b c` refreshes all named snaps in one transaction.
        let mut args = vec!["snap", "refresh"];
        args.extend(names.iter().copied());

        let status = sudo::run_sudo(&args).context("Failed to run snap refresh")?;
        let targets = if names.is_empty() { vec!["all"] } else { names };
        Ok(util::batch_results(&targets, &status, "snap refresh"))
    }

    async fn remove(&self, packages: &[String]) -> Result<Vec<InstallResult>> {
        if packages.is_empty() {
            return Ok(vec![]);
        }

        let mut args = vec!["snap", "remove"];
        args.extend(packages.iter().map(String::as_str));

        let status = sudo::run_sudo(&args).context("Failed to run snap remove")?;
        Ok(util::batch_results(packages, &status, "snap remove"))
    }

    fn needs_root(&self) -> bool {
        true
    }
}

/// Parse `snap list`: `Name Version Rev Tracking Publisher Notes`.
fn parse_snap_list(stdout: &str) -> Vec<(String, String)> {
    stdout
        .lines()
        .skip(1) // header
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            Some((parts.next()?.to_string(), parts.next()?.to_string()))
        })
        .collect()
}

/// Parse `snap refresh --list`: `Name Version Rev Size Publisher Notes`,
/// where `Version` is the one the refresh would install.
fn parse_refresh_list(stdout: &str) -> Vec<Package> {
    stdout
        .lines()
        .filter(|line| !line.starts_with("Name ") && !line.trim().is_empty())
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            let (name, version) = (parts.next()?, parts.next()?);
            let mut pkg = Package::new(name, version);
            pkg.installed = true;
            Some(pkg)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_refresh_list() {
        let out = "\
Name                Version   Rev    Size   Publisher    Notes
oracle-cloud-agent  1.66.0-5  141    140MB  oci.osi      classic
firefox             133.0.3-1 5437   281MB  mozilla**    -
";
        let pkgs = parse_refresh_list(out);
        let got: Vec<(&str, &str)> = pkgs
            .iter()
            .map(|p| (p.name.as_str(), p.version.as_str()))
            .collect();
        assert_eq!(
            got,
            vec![("oracle-cloud-agent", "1.66.0-5"), ("firefox", "133.0.3-1")]
        );
        assert!(pkgs.iter().all(|p| p.installed));
        assert!(parse_refresh_list("").is_empty());
    }

    #[test]
    fn parses_snap_list() {
        let out = "\
Name                Version    Rev    Tracking         Publisher    Notes
core18              20261023   3267   latest/stable    canonical**  base
oracle-cloud-agent  1.64.0-17  137    latest/stable/…  oci.osi      classic,held
";
        assert_eq!(
            parse_snap_list(out),
            vec![
                ("core18".to_string(), "20261023".to_string()),
                ("oracle-cloud-agent".to_string(), "1.64.0-17".to_string()),
            ]
        );
    }
}
