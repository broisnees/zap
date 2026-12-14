use anyhow::{Context, Result};
use async_trait::async_trait;
use std::collections::HashMap;
use std::process::{Command, Stdio};

use super::sudo;
use super::util::{self, command_exists};
use super::{InstallResult, Package, PackageExtra, PackageManager};

/// Zypper package manager backend for openSUSE
pub struct ZypperBackend;

impl ZypperBackend {
    pub fn new() -> Result<Self> {
        if !command_exists("zypper") {
            anyhow::bail!("zypper is not available on this system");
        }
        Ok(Self)
    }

    fn parse_zypper_search(&self, output: &str) -> Vec<Package> {
        let mut packages = vec![];

        for line in output.lines() {
            // Skip header lines and separators
            if line.starts_with("S ")
                || line.starts_with("--")
                || line.is_empty()
                || line.starts_with("Loading")
            {
                continue;
            }

            // Format: "S | Name | Summary | Type"
            // Or: "i | package-name | Description here | package"
            let parts: Vec<&str> = line.split('|').map(|s| s.trim()).collect();
            if parts.len() >= 3 {
                let status = parts[0];
                let name = parts[1].to_string();
                let description = parts[2].to_string();
                let installed = status.contains('i');

                if !name.is_empty() && !name.starts_with("S ") {
                    packages.push(Package {
                        name,
                        version: String::new(),
                        description: if description.is_empty() {
                            None
                        } else {
                            Some(description)
                        },
                        popularity: 0.0,
                        installed,
                        maintainer: None,
                        url: None,
                        extra: PackageExtra::default(),
                    });
                }
            }
        }

        packages
    }

    fn parse_zypper_info(&self, output: &str) -> Option<Package> {
        let mut name = String::new();
        let mut version = String::new();
        let mut description = String::new();
        let mut url = None;
        let mut in_description = false;

        for line in output.lines() {
            if in_description {
                if line.starts_with("  ") || line.starts_with("\t") {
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
                    "Name" => name = value.to_string(),
                    "Version" => version = value.to_string(),
                    "Summary" => description = value.to_string(),
                    "Description" => {
                        description = value.to_string();
                        in_description = true;
                    }
                    "URL" => {
                        if !value.is_empty() {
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
            maintainer: None,
            url,
            extra: PackageExtra::default(),
        })
    }
}

#[async_trait]
impl PackageManager for ZypperBackend {
    fn name(&self) -> &str {
        "zypper (openSUSE)"
    }

    fn id(&self) -> &str {
        "zypper"
    }

    async fn search(&self, query: &str) -> Result<Vec<Package>> {
        if query.len() < 2 {
            return Ok(vec![]);
        }

        let output = Command::new("zypper")
            .args(["search", query])
            .output()
            .context("Failed to run zypper search")?;

        let stdout = String::from_utf8_lossy(&output.stdout);
        let mut packages = self.parse_zypper_search(&stdout);
        // Installed state comes from the table's status column; versions for
        // the kept rows come from one `zypper info` over all of them (was one
        // `zypper info` per row, before truncating).
        packages.truncate(30);
        if !packages.is_empty() {
            let names: Vec<&str> = packages.iter().map(|p| p.name.as_str()).collect();
            let versions = zypper_info_versions(&names);
            for pkg in &mut packages {
                if let Some(v) = versions.get(&pkg.name) {
                    pkg.version = v.clone();
                }
            }
        }

        Ok(packages)
    }

    async fn info(&self, packages: &[&str]) -> Result<Vec<Package>> {
        let mut results = vec![];

        for pkg_name in packages {
            let output = Command::new("zypper")
                .args(["info", pkg_name])
                .output()
                .context("Failed to run zypper info")?;

            if output.status.success() {
                let stdout = String::from_utf8_lossy(&output.stdout);
                if let Some(mut pkg) = self.parse_zypper_info(&stdout) {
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

        println!("--> Installing packages with zypper...");

        let mut args = vec!["zypper", "install", "-y"];
        args.extend(pkg_names.iter().copied());

        let status = sudo::run_sudo(&args).context("Failed to run zypper install")?;
        Ok(util::batch_results(&pkg_names, &status, "zypper install"))
    }

    fn is_installed(&self, package: &str) -> Result<bool> {
        let output = Command::new("rpm")
            .args(["-q", package])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?;

        Ok(output.success())
    }

    fn list_installed(&self) -> Result<Vec<(String, String)>> {
        let output = Command::new("rpm")
            .args(["-qa", "--queryformat", "%{NAME} %{VERSION}\n"])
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
        println!("--> Refreshing repositories...");
        let _ = sudo::run_sudo_output(&["zypper", "--non-interactive", "refresh"]);

        let output = Command::new("zypper")
            .args(["--non-interactive", "list-updates"])
            .output()
            .context("Failed to check for updates")?;

        if !output.status.success() {
            anyhow::bail!(
                "zypper list-updates failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }

        Ok(parse_list_updates(&String::from_utf8_lossy(&output.stdout)))
    }

    async fn update(&self, packages: &[Package]) -> Result<Vec<InstallResult>> {
        let names: Vec<&str> = packages.iter().map(|p| p.name.as_str()).collect();

        println!("--> Upgrading packages with zypper...");
        let mut args = vec!["zypper", "--non-interactive", "update"];
        args.extend(names.iter().copied());

        let status = sudo::run_sudo(&args).context("Failed to run zypper update")?;
        let targets = if names.is_empty() { vec!["all"] } else { names };
        Ok(util::batch_results(&targets, &status, "zypper update"))
    }

    async fn remove(&self, packages: &[String]) -> Result<Vec<InstallResult>> {
        if packages.is_empty() {
            return Ok(vec![]);
        }

        let mut args = vec!["zypper", "--non-interactive", "remove"];
        args.extend(packages.iter().map(String::as_str));

        let status = sudo::run_sudo(&args).context("Failed to run zypper remove")?;
        Ok(util::batch_results(packages, &status, "zypper remove"))
    }

    fn needs_root(&self) -> bool {
        true
    }
}

/// `Version` of each name in one `zypper info` call over many packages.
fn zypper_info_versions(names: &[&str]) -> HashMap<String, String> {
    let output = Command::new("zypper")
        .args(["--non-interactive", "info"])
        .args(names)
        .stderr(Stdio::null())
        .output();
    match output {
        Ok(out) => parse_info_versions(&String::from_utf8_lossy(&out.stdout)),
        Err(_) => HashMap::new(),
    }
}

/// Map each `Name` to the `Version` that follows it, across many info blocks.
fn parse_info_versions(stdout: &str) -> HashMap<String, String> {
    let mut versions = HashMap::new();
    let mut current: Option<String> = None;
    for line in stdout.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        match key.trim() {
            "Name" => current = Some(value.trim().to_string()),
            "Version" => {
                if let Some(name) = current.take() {
                    versions.entry(name).or_insert_with(|| value.trim().to_string());
                }
            }
            _ => {}
        }
    }
    versions
}

/// Parse `zypper list-updates`:
/// `S | Repository | Name | Current Version | Available Version | Arch`.
fn parse_list_updates(stdout: &str) -> Vec<Package> {
    let mut updates: Vec<Package> = Vec::new();
    for line in stdout.lines() {
        let cols: Vec<&str> = line.split('|').map(str::trim).collect();
        if cols.len() < 6 || cols[2].is_empty() || cols[2] == "Name" {
            continue;
        }
        // Several arches of one name collapse into one upgrade target.
        if updates.iter().any(|p| p.name == cols[2]) {
            continue;
        }
        let mut pkg = Package::new(cols[2], cols[4]);
        pkg.installed = true;
        pkg.extra.current_version = (!cols[3].is_empty()).then(|| cols[3].to_string());
        updates.push(pkg);
    }
    updates
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_list_updates_table() {
        let out = "\
Loading repository data...
Reading installed packages...
S | Repository             | Name            | Current Version      | Available Version    | Arch
--+------------------------+-----------------+----------------------+----------------------+-------
v | Main Update Repository | aaa_base        | 84.87+git20180409-1  | 84.87+git20180409-2  | x86_64
v | Main Update Repository | libopenssl3     | 3.1.4-150600.5.7.1   | 3.1.4-150600.5.10.1  | x86_64
v | Main Update Repository | libopenssl3     | 3.1.4-150600.5.7.1   | 3.1.4-150600.5.10.1  | i586
v | repo-oss               | vim             | 9.1.0330-1.1         | 9.1.0836-1.1         | x86_64
";
        let pkgs = parse_list_updates(out);
        let got: Vec<(&str, &str, Option<&str>)> = pkgs
            .iter()
            .map(|p| {
                (
                    p.name.as_str(),
                    p.version.as_str(),
                    p.extra.current_version.as_deref(),
                )
            })
            .collect();
        assert_eq!(
            got,
            vec![
                ("aaa_base", "84.87+git20180409-2", Some("84.87+git20180409-1")),
                ("libopenssl3", "3.1.4-150600.5.10.1", Some("3.1.4-150600.5.7.1")),
                ("vim", "9.1.0836-1.1", Some("9.1.0330-1.1")),
            ]
        );
        assert!(pkgs.iter().all(|p| p.installed));
    }

    #[test]
    fn parses_no_updates() {
        assert!(parse_list_updates("Loading repository data...\nNo updates found.\n").is_empty());
    }

    #[test]
    fn parses_multi_block_info() {
        let out = "\
Information for package vim:
----------------------------
Repository     : Main Repository (OSS)
Name           : vim
Version        : 9.1.0836-1.1
Arch           : x86_64

Information for package git:
----------------------------
Name           : git
Version        : 2.47.0-1.1
";
        let v = parse_info_versions(out);
        assert_eq!(v.get("vim").map(String::as_str), Some("9.1.0836-1.1"));
        assert_eq!(v.get("git").map(String::as_str), Some("2.47.0-1.1"));
    }
}
