use std::process::{Command, Stdio};

use anyhow::{Context, Result};
use async_trait::async_trait;
use serde_json::Value;

use std::collections::HashSet;

use super::{
    bootstrap::{ensure_tool, BootstrapTarget},
    util, InstallResult, Package, PackageExtra, PackageManager,
};

/// Scoop backend for Windows
pub struct ScoopBackend;

impl ScoopBackend {
    pub fn new() -> Result<Self> {
        ensure_tool(BootstrapTarget::Scoop)?;
        Ok(Self)
    }

    fn run_scoop(args: &[&str]) -> Result<String> {
        let output = Command::new("scoop")
            .args(args)
            .output()
            .with_context(|| format!("Failed to run scoop {:?}", args))?;

        if !output.status.success() {
            anyhow::bail!("scoop command failed (status: {:?})", output.status.code());
        }

        Ok(String::from_utf8_lossy(&output.stdout).to_string())
    }

    fn run_scoop_json(args: &[&str]) -> Result<Value> {
        let mut extended = args.to_vec();
        extended.push("--json");
        let stdout = Self::run_scoop(&extended)?;
        let value: Value =
            serde_json::from_str(&stdout).context("Failed to parse scoop JSON output")?;
        Ok(value)
    }

    fn parse_packages(value: &Value) -> Vec<Package> {
        fn parse_entry(entry: &Value) -> Option<Package> {
            let name = entry
                .get("Name")
                .or_else(|| entry.get("name"))
                .and_then(|v| v.as_str())
                .or_else(|| entry.get("app").and_then(|v| v.as_str()))?
                .to_string();

            let version = entry
                .get("Version")
                .or_else(|| entry.get("version"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();

            let description = entry
                .get("Description")
                .or_else(|| entry.get("description"))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());

            let bucket = entry
                .get("Bucket")
                .or_else(|| entry.get("bucket"))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());

            let mut pkg = Package {
                name,
                version,
                description,
                popularity: 0.0,
                installed: false,
                maintainer: None,
                url: None,
                extra: PackageExtra::default(),
            };

            if let Some(bucket_name) = bucket {
                pkg.extra.categories = vec![bucket_name];
            }

            Some(pkg)
        }

        if let Some(arr) = value.as_array() {
            return arr.iter().filter_map(parse_entry).collect();
        }

        if let Some(arr) = value
            .get("results")
            .or_else(|| value.get("Results"))
            .and_then(|v| v.as_array())
        {
            return arr.iter().filter_map(parse_entry).collect();
        }

        vec![]
    }

    fn parse_list(output: &str) -> Vec<(String, String)> {
        output
            .lines()
            .filter_map(|line| {
                let parts: Vec<_> = line.split_whitespace().collect();
                if parts.len() >= 2 {
                    Some((parts[0].to_string(), parts[1].to_string()))
                } else {
                    None
                }
            })
            .collect()
    }
}

#[async_trait]
impl PackageManager for ScoopBackend {
    fn name(&self) -> &str {
        "Scoop"
    }

    fn id(&self) -> &str {
        "scoop"
    }

    async fn search(&self, query: &str) -> Result<Vec<Package>> {
        if query.len() < 2 {
            return Ok(vec![]);
        }

        let json = Self::run_scoop_json(&["search", query])?;
        let mut packages = Self::parse_packages(&json);
        packages.truncate(50);

        // One `scoop list` for the installed set (was one per result).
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
        for pkg in packages {
            let json = Self::run_scoop_json(&["info", pkg])?;
            let mut parsed = Self::parse_packages(&json);
            if let Some(mut pkg_info) = parsed.pop() {
                pkg_info.installed = self.is_installed(&pkg_info.name)?;
                results.push(pkg_info);
            }
        }
        Ok(results)
    }

    async fn install(&self, packages: &[Package]) -> Result<Vec<InstallResult>> {
        let mut results = vec![];
        if packages.is_empty() {
            return Ok(results);
        }

        for pkg in packages {
            println!("--> Installing {} with scoop...", pkg.name);
            let status = Command::new("scoop")
                .args(["install", &pkg.name])
                .stdin(Stdio::inherit())
                .stdout(Stdio::inherit())
                .stderr(Stdio::inherit())
                .status()
                .context("Failed to run scoop install")?;

            let success = status.success();
            results.push(InstallResult {
                package: pkg.name.clone(),
                success,
                message: if success {
                    None
                } else {
                    Some("scoop install failed".to_string())
                },
            });
        }

        Ok(results)
    }

    fn is_installed(&self, package: &str) -> Result<bool> {
        let output = Self::run_scoop(&["list", package])?;
        Ok(Self::parse_list(&output)
            .into_iter()
            .any(|(name, _)| name == package))
    }

    fn list_installed(&self) -> Result<Vec<(String, String)>> {
        let output = Self::run_scoop(&["list"])?;
        Ok(Self::parse_list(&output))
    }

    async fn check_updates(&self) -> Result<Vec<Package>> {
        let output = Self::run_scoop(&["status"])?;
        Ok(parse_status(&output))
    }

    async fn update(&self, packages: &[Package]) -> Result<Vec<InstallResult>> {
        let names: Vec<&str> = packages.iter().map(|p| p.name.as_str()).collect();

        // Bare `scoop update` only updates scoop itself; `*` means every app.
        let mut args = vec!["update"];
        if names.is_empty() {
            println!("--> Updating all scoop apps...");
            args.push("*");
        } else {
            args.extend(names.iter().copied());
        }

        let status = util::run_inherit("scoop", &args).context("Failed to run scoop update")?;
        let targets = if names.is_empty() { vec!["all"] } else { names };
        Ok(util::batch_results(&targets, &status, "scoop update"))
    }

    async fn remove(&self, packages: &[String]) -> Result<Vec<InstallResult>> {
        if packages.is_empty() {
            return Ok(vec![]);
        }

        let mut args = vec!["uninstall"];
        args.extend(packages.iter().map(String::as_str));

        let status = util::run_inherit("scoop", &args).context("Failed to run scoop uninstall")?;
        Ok(util::batch_results(packages, &status, "scoop uninstall"))
    }
}

/// Parse `scoop status`: the table
/// `Name | Installed Version | Latest Version | Missing Dependencies | Info`,
/// or the older `name: 1.0 -> 1.1` lines.
fn parse_status(stdout: &str) -> Vec<Package> {
    let make = |name: &str, current: &str, latest: &str| {
        let mut pkg = Package::new(name, latest);
        pkg.installed = true;
        pkg.extra.current_version = Some(current.to_string()).filter(|v| !v.is_empty());
        pkg
    };

    let table = super::winget::parse_table(stdout);
    if !table.is_empty() {
        return table
            .iter()
            .filter_map(|cells| match cells.as_slice() {
                // Rows without a latest version only report missing deps etc.
                [name, current, latest, ..] if !name.is_empty() && !latest.is_empty() => {
                    Some(make(name, current, latest))
                }
                _ => None,
            })
            .collect();
    }

    stdout
        .lines()
        .filter_map(|line| {
            let (name, rest) = line.trim().split_once(':')?;
            let (current, latest) = rest.split_once("->")?;
            let latest = latest.split_whitespace().next()?;
            Some(make(name.trim(), current.trim(), latest))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_status_table() {
        let out = "\
Scoop is up to date.

Name    Installed Version Latest Version Missing Dependencies Info
----    ----------------- -------------- -------------------- ----
7zip    23.01             24.08
nodejs  22.11.0           23.4.0                              Held package
python  3.12.7                           libffi
";
        let pkgs = parse_status(out);
        let got: Vec<(&str, &str, Option<&str>)> = pkgs
            .iter()
            .map(|p| (p.name.as_str(), p.version.as_str(), p.extra.current_version.as_deref()))
            .collect();
        assert_eq!(
            got,
            vec![
                ("7zip", "24.08", Some("23.01")),
                ("nodejs", "23.4.0", Some("22.11.0")),
            ]
        );
    }

    #[test]
    fn parses_status_arrows() {
        let out = "Updates are available for:\n    git: 2.40.0 -> 2.41.0\n    curl: 8.1.0 -> 8.2.0\n";
        let pkgs = parse_status(out);
        assert_eq!(pkgs.len(), 2);
        assert_eq!(pkgs[0].name, "git");
        assert_eq!(pkgs[0].version, "2.41.0");
        assert_eq!(pkgs[0].extra.current_version.as_deref(), Some("2.40.0"));
        assert!(parse_status("Scoop is up to date.\nEverything is ok!\n").is_empty());
    }
}
