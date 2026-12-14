use std::process::{Command, Stdio};

use anyhow::{Context, Result};
use async_trait::async_trait;

use std::collections::HashSet;

use super::{
    bootstrap::{ensure_tool, BootstrapTarget},
    util, InstallResult, Package, PackageExtra, PackageManager,
};

/// Chocolatey backend for Windows
pub struct ChocoBackend;

impl ChocoBackend {
    pub fn new() -> Result<Self> {
        ensure_tool(BootstrapTarget::Choco)?;
        Ok(Self)
    }

    fn run_choco(args: &[&str]) -> Result<String> {
        let output = Command::new("choco")
            .args(args)
            .output()
            .with_context(|| format!("Failed to run choco {:?}", args))?;

        if !output.status.success() {
            anyhow::bail!("choco command failed (status: {:?})", output.status.code());
        }

        Ok(String::from_utf8_lossy(&output.stdout).to_string())
    }

    fn parse_limitoutput(&self, output: &str) -> Vec<Package> {
        output
            .lines()
            .filter_map(|line| {
                if let Some((name, rest)) = line.split_once('|') {
                    let version = rest.trim().to_string();
                    let pkg = Package {
                        name: name.trim().to_string(),
                        version,
                        description: None,
                        popularity: 0.0,
                        installed: false,
                        maintainer: None,
                        url: None,
                        extra: PackageExtra::default(),
                    };
                    Some(pkg)
                } else {
                    None
                }
            })
            .collect()
    }

    fn get_package_info(&self, package: &str) -> Result<Option<Package>> {
        // Use `choco info` for detailed metadata if available, fallback to search
        let output = Command::new("choco")
            .args(["info", package])
            .output()
            .context("Failed to run choco info")?;

        if !output.status.success() {
            return Ok(None);
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        let mut title = None;
        let mut version = String::new();
        let mut description = Vec::new();
        let mut url = None;

        for line in stdout.lines() {
            if let Some(rest) = line.strip_prefix("Title:") {
                title = Some(rest.trim().to_string());
            } else if let Some(rest) = line.strip_prefix("Version:") {
                version = rest.trim().to_string();
            } else if let Some(rest) = line.strip_prefix("Summary:") {
                description.push(rest.trim().to_string());
            } else if let Some(rest) = line.strip_prefix("Description:") {
                description.push(rest.trim().to_string());
            } else if let Some(rest) = line.strip_prefix("Project URL:") {
                let trimmed = rest.trim();
                if !trimmed.is_empty() && trimmed != "n/a" {
                    url = Some(trimmed.to_string());
                }
            }
        }

        if version.is_empty() {
            // fallback to search for version
            if let Some(pkg) = self
                .parse_limitoutput(&Self::run_choco(&[
                    "search",
                    package,
                    "--exact",
                    "--limitoutput",
                ])?) // safe recursion?
                .into_iter()
                .next()
            {
                version = pkg.version;
            }
        }

        let mut combined_description = if description.is_empty() {
            None
        } else {
            Some(description.join(" "))
        };

        if combined_description.is_none() {
            combined_description = title.clone();
        }

        Ok(Some(Package {
            name: package.to_string(),
            version,
            description: combined_description,
            popularity: 0.0,
            installed: false,
            maintainer: None,
            url,
            extra: PackageExtra::default(),
        }))
    }
}

#[async_trait]
impl PackageManager for ChocoBackend {
    fn name(&self) -> &str {
        "Chocolatey"
    }

    fn id(&self) -> &str {
        "choco"
    }

    async fn search(&self, query: &str) -> Result<Vec<Package>> {
        if query.len() < 2 {
            return Ok(vec![]);
        }

        let stdout = Self::run_choco(&["search", query, "--limitoutput"])?;
        let mut packages = self.parse_limitoutput(&stdout);
        packages.truncate(50);

        // One `choco list` for the installed set (was one per result).
        if !packages.is_empty() {
            let installed: HashSet<String> = self
                .list_installed()
                .unwrap_or_default()
                .into_iter()
                .map(|(name, _)| name.to_ascii_lowercase())
                .collect();
            for pkg in &mut packages {
                pkg.installed = installed.contains(&pkg.name.to_ascii_lowercase());
            }
        }

        Ok(packages)
    }

    async fn info(&self, packages: &[&str]) -> Result<Vec<Package>> {
        let mut results = vec![];
        for pkg in packages {
            if let Some(mut details) = self.get_package_info(pkg)? {
                details.installed = self.is_installed(pkg)?;
                results.push(details);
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
            println!("--> Installing {} with choco...", pkg.name);
            let status = Command::new("choco")
                .args(["install", &pkg.name, "-y"])
                .stdin(Stdio::inherit())
                .stdout(Stdio::inherit())
                .stderr(Stdio::inherit())
                .status()
                .context("Failed to run choco install")?;

            let success = status.success();
            results.push(InstallResult {
                package: pkg.name.clone(),
                success,
                message: if success {
                    None
                } else {
                    Some("choco install failed".to_string())
                },
            });
        }

        Ok(results)
    }

    fn is_installed(&self, package: &str) -> Result<bool> {
        let stdout =
            Self::run_choco(&["list", package, "--local-only", "--exact", "--limitoutput"])?;
        Ok(!self.parse_limitoutput(&stdout).is_empty())
    }

    fn list_installed(&self) -> Result<Vec<(String, String)>> {
        let stdout = Self::run_choco(&["list", "--local-only", "--limitoutput"])?;
        Ok(self
            .parse_limitoutput(&stdout)
            .into_iter()
            .map(|pkg| (pkg.name, pkg.version))
            .collect())
    }

    async fn check_updates(&self) -> Result<Vec<Package>> {
        let stdout = Self::run_choco(&["outdated", "--limitoutput"])?;
        Ok(parse_outdated(&stdout))
    }

    async fn update(&self, packages: &[Package]) -> Result<Vec<InstallResult>> {
        let names: Vec<&str> = packages.iter().map(|p| p.name.as_str()).collect();

        let mut args = vec!["upgrade"];
        if names.is_empty() {
            println!("--> Upgrading all choco packages...");
            args.push("all");
        } else {
            args.extend(names.iter().copied());
        }
        args.push("-y");

        let status = util::run_inherit("choco", &args).context("Failed to run choco upgrade")?;
        let targets = if names.is_empty() { vec!["all"] } else { names };
        Ok(util::batch_results(&targets, &status, "choco upgrade"))
    }

    async fn remove(&self, packages: &[String]) -> Result<Vec<InstallResult>> {
        if packages.is_empty() {
            return Ok(vec![]);
        }

        let mut args = vec!["uninstall"];
        args.extend(packages.iter().map(String::as_str));
        args.push("-y");

        let status = util::run_inherit("choco", &args).context("Failed to run choco uninstall")?;
        Ok(util::batch_results(packages, &status, "choco uninstall"))
    }
}

/// Parse `choco outdated --limitoutput`: `name|current|available|pinned`.
fn parse_outdated(stdout: &str) -> Vec<Package> {
    stdout
        .lines()
        .filter_map(|line| {
            let mut cols = line.trim().split('|');
            let (name, current, available) = (cols.next()?, cols.next()?, cols.next()?);
            let pinned = cols.next().is_some_and(|p| p.eq_ignore_ascii_case("true"));
            if name.is_empty() || available.is_empty() || pinned {
                return None;
            }
            let mut pkg = Package::new(name, available);
            pkg.installed = true;
            pkg.extra.current_version = Some(current.to_string()).filter(|v| !v.is_empty());
            Some(pkg)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_outdated() {
        let out = "\
git|2.46.0|2.47.1|false
7zip|23.1.0|24.8.0|false
nodejs|22.11.0|23.4.0|true
";
        let pkgs = parse_outdated(out);
        let got: Vec<(&str, &str, Option<&str>)> = pkgs
            .iter()
            .map(|p| (p.name.as_str(), p.version.as_str(), p.extra.current_version.as_deref()))
            .collect();
        assert_eq!(
            got,
            vec![
                ("git", "2.47.1", Some("2.46.0")),
                ("7zip", "24.8.0", Some("23.1.0")),
            ]
        );
        assert!(pkgs.iter().all(|p| p.installed));
        assert!(parse_outdated("").is_empty());
    }
}
