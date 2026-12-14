use anyhow::{Context, Result};
use async_trait::async_trait;
use serde_json::Value;
use std::process::{Command, Stdio};

use super::util::{self, command_exists};
use super::{InstallResult, Package, PackageExtra, PackageManager};

/// Parallel bottle downloads on brew >= 4.6; older versions ignore it.
const DOWNLOAD_CONCURRENCY: (&str, &str) = ("HOMEBREW_DOWNLOAD_CONCURRENCY", "auto");

/// Homebrew backend for macOS / Linuxbrew.
///
/// Everything is driven through the `brew` CLI rather than the web API: a single
/// `brew info --json=v2` call returns descriptions, versions, dependencies *and*
/// installed status for every candidate at once, instead of one HTTP round-trip
/// per package. All subprocess work runs on a blocking thread so it never stalls
/// the async search loop.
pub struct BrewBackend;

impl BrewBackend {
    pub fn new() -> Result<Self> {
        if !command_exists("brew") {
            anyhow::bail!("Homebrew is not installed. Install it from https://brew.sh");
        }
        Ok(Self)
    }

    /// Candidate formula/cask names matching `query`, via `brew search`.
    async fn brew_search(query: &str) -> Result<Vec<String>> {
        let query = query.to_string();
        let output = tokio::task::spawn_blocking(move || {
            Command::new("brew").arg("search").arg(&query).output()
        })
        .await
        .context("brew search task panicked")?
        .context("Failed to run brew search")?;

        // `brew search` exits non-zero when nothing matches — treat as empty.
        if !output.status.success() {
            return Ok(vec![]);
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        let names: Vec<String> = stdout
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with("==>") && !l.starts_with("If you meant"))
            .take(40) // cap so the follow-up `brew info` stays fast
            .map(str::to_string)
            .collect();

        Ok(names)
    }

    /// Full metadata for the given names in one `brew info --json=v2` call.
    async fn brew_info(names: &[String]) -> Result<Vec<Package>> {
        if names.is_empty() {
            return Ok(vec![]);
        }

        let names = names.to_vec();
        let output = tokio::task::spawn_blocking(move || {
            Command::new("brew")
                .arg("info")
                .arg("--json=v2")
                .args(&names)
                .output()
        })
        .await
        .context("brew info task panicked")?
        .context("Failed to run brew info")?;

        if !output.status.success() {
            return Ok(vec![]);
        }

        let value: Value = serde_json::from_slice(&output.stdout).unwrap_or(Value::Null);
        let mut packages = Vec::new();

        if let Some(formulae) = value.get("formulae").and_then(Value::as_array) {
            packages.extend(formulae.iter().filter_map(parse_formula));
        }
        if let Some(casks) = value.get("casks").and_then(Value::as_array) {
            packages.extend(casks.iter().filter_map(parse_cask));
        }

        Ok(packages)
    }
}

#[async_trait]
impl PackageManager for BrewBackend {
    fn name(&self) -> &str {
        "Homebrew"
    }

    fn id(&self) -> &str {
        "brew"
    }

    async fn search(&self, query: &str) -> Result<Vec<Package>> {
        if query.len() < 2 {
            return Ok(vec![]);
        }
        let names = Self::brew_search(query).await?;
        Self::brew_info(&names).await
    }

    async fn info(&self, packages: &[&str]) -> Result<Vec<Package>> {
        let names: Vec<String> = packages.iter().map(|s| s.to_string()).collect();
        Self::brew_info(&names).await
    }

    async fn install(&self, packages: &[Package]) -> Result<Vec<InstallResult>> {
        let mut results = vec![];

        for package in packages {
            let is_cask = package.extra.brew_cask.unwrap_or(false);

            println!(
                "--> Installing {}{}...",
                package.name,
                if is_cask { " (cask)" } else { "" }
            );

            let mut cmd = Command::new("brew");
            cmd.env(DOWNLOAD_CONCURRENCY.0, DOWNLOAD_CONCURRENCY.1)
                .arg("install");
            if is_cask {
                cmd.arg("--cask");
            }
            cmd.arg(&package.name)
                .stdin(Stdio::inherit())
                .stdout(Stdio::inherit())
                .stderr(Stdio::inherit());

            let status = cmd.status().context("Failed to run brew install")?;

            results.push(InstallResult {
                package: package.name.clone(),
                success: status.success(),
                message: if status.success() {
                    None
                } else {
                    Some("brew install failed".to_string())
                },
            });
        }

        Ok(results)
    }

    fn is_installed(&self, package: &str) -> Result<bool> {
        for kind in ["--formula", "--cask"] {
            let ok = Command::new("brew")
                .args(["list", kind, package])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            if ok {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn list_installed(&self) -> Result<Vec<(String, String)>> {
        let mut installed = vec![];

        for kind in ["--formula", "--cask"] {
            let output = Command::new("brew")
                .args(["list", kind, "--versions"])
                .output()?;
            if output.status.success() {
                let stdout = String::from_utf8_lossy(&output.stdout);
                for line in stdout.lines() {
                    let mut parts = line.split_whitespace();
                    if let (Some(name), Some(version)) = (parts.next(), parts.next()) {
                        installed.push((name.to_string(), version.to_string()));
                    }
                }
            }
        }

        Ok(installed)
    }

    async fn update(&self, packages: &[Package]) -> Result<Vec<InstallResult>> {
        let mut args = vec!["upgrade".to_string()];
        args.extend(packages.iter().map(|p| p.name.clone()));

        let status = Command::new("brew")
            .env(DOWNLOAD_CONCURRENCY.0, DOWNLOAD_CONCURRENCY.1)
            .args(&args)
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .status()
            .context("Failed to run brew upgrade")?;
        let success = status.success();

        let targets: Vec<String> = if packages.is_empty() {
            vec!["all".to_string()]
        } else {
            packages.iter().map(|p| p.name.clone()).collect()
        };

        Ok(targets
            .into_iter()
            .map(|package| InstallResult {
                package,
                success,
                message: if success {
                    None
                } else {
                    Some("brew upgrade failed".to_string())
                },
            })
            .collect())
    }

    async fn check_updates(&self) -> Result<Vec<Package>> {
        let output = tokio::task::spawn_blocking(|| {
            Command::new("brew").args(["outdated", "--json=v2"]).output()
        })
        .await
        .context("brew outdated task panicked")?
        .context("Failed to check for updates")?;

        // `brew outdated` exits 1 when something is outdated; judge by stdout.
        if output.stdout.is_empty() && !output.status.success() {
            anyhow::bail!(
                "brew outdated failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }

        // The listing already has installed and current versions: no
        // follow-up `brew info` needed.
        Ok(parse_outdated(&output.stdout))
    }

    async fn remove(&self, packages: &[String]) -> Result<Vec<InstallResult>> {
        if packages.is_empty() {
            return Ok(vec![]);
        }

        // `brew uninstall` handles formulae and casks alike.
        let mut args = vec!["uninstall"];
        args.extend(packages.iter().map(String::as_str));

        let status = util::run_inherit("brew", &args).context("Failed to run brew uninstall")?;
        Ok(util::batch_results(packages, &status, "brew uninstall"))
    }
}

/// Parse `brew outdated --json=v2`:
/// `{"formulae": [{name, installed_versions, current_version}], "casks": [...]}`.
fn parse_outdated(stdout: &[u8]) -> Vec<Package> {
    let value: Value = serde_json::from_slice(stdout).unwrap_or(Value::Null);
    let mut updates = Vec::new();

    for (section, is_cask) in [("formulae", false), ("casks", true)] {
        let Some(items) = value.get(section).and_then(Value::as_array) else {
            continue;
        };
        for item in items {
            let Some(name) = item
                .get("name")
                .or_else(|| item.get("token"))
                .and_then(Value::as_str)
            else {
                continue;
            };
            let latest = item
                .get("current_version")
                .and_then(Value::as_str)
                .unwrap_or("latest");
            // The newest installed keg is the one in use.
            let installed = item
                .get("installed_versions")
                .and_then(Value::as_array)
                .and_then(|versions| {
                    versions
                        .iter()
                        .filter_map(Value::as_str)
                        .max_by(|a, b| util::version_cmp(a, b))
                })
                .map(str::to_string);

            let mut pkg = Package::new(name, latest);
            pkg.installed = true;
            pkg.extra.current_version = installed;
            pkg.extra.out_of_date = Some(1);
            pkg.extra.brew_cask = Some(is_cask);
            updates.push(pkg);
        }
    }

    updates
}

/// Parse one entry from the `formulae` array of `brew info --json=v2`.
fn parse_formula(v: &Value) -> Option<Package> {
    let name = v
        .get("name")
        .or_else(|| v.get("full_name"))
        .and_then(Value::as_str)?
        .to_string();

    let version = v
        .get("versions")
        .and_then(|ver| ver.get("stable"))
        .and_then(Value::as_str)
        .unwrap_or("latest")
        .to_string();

    let dependencies = v
        .get("dependencies")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(|d| d.as_str().map(str::to_string)).collect())
        .unwrap_or_default();

    let license = v
        .get("license")
        .and_then(Value::as_str)
        .map(|l| vec![l.to_string()])
        .unwrap_or_default();

    // `installed` is an array of installed kegs; non-empty means it's present.
    let installed = v
        .get("installed")
        .and_then(Value::as_array)
        .map(|a| !a.is_empty())
        .unwrap_or(false);

    Some(Package {
        name,
        version,
        description: v.get("desc").and_then(Value::as_str).map(str::to_string),
        popularity: 0.0,
        installed,
        maintainer: None,
        url: v.get("homepage").and_then(Value::as_str).map(str::to_string),
        extra: PackageExtra {
            brew_cask: Some(false),
            depends: dependencies,
            license,
            ..Default::default()
        },
    })
}

/// Parse one entry from the `casks` array of `brew info --json=v2`.
fn parse_cask(v: &Value) -> Option<Package> {
    let token = v.get("token").and_then(Value::as_str)?.to_string();

    let name = v
        .get("name")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(Value::as_str)
        .unwrap_or(&token)
        .to_string();

    let version = v
        .get("version")
        .and_then(Value::as_str)
        .unwrap_or("latest")
        .to_string();

    // For casks `installed` is a version string (or null).
    let installed = v.get("installed").map(|i| !i.is_null()).unwrap_or(false);

    Some(Package {
        name: token.clone(),
        version,
        description: v
            .get("desc")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or(Some(name)),
        popularity: 0.0,
        installed,
        maintainer: None,
        url: v.get("homepage").and_then(Value::as_str).map(str::to_string),
        extra: PackageExtra {
            brew_tap: Some(format!("cask/{token}")),
            brew_cask: Some(true),
            ..Default::default()
        },
    })
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_outdated_json() {
        let out = br#"{
  "formulae": [
    {
      "name": "git",
      "installed_versions": ["2.46.0", "2.47.0"],
      "current_version": "2.47.1",
      "pinned": false,
      "pinned_version": null
    },
    {
      "name": "openssl@3",
      "installed_versions": ["3.4.0"],
      "current_version": "3.4.0_1",
      "pinned": false,
      "pinned_version": null
    }
  ],
  "casks": [
    {
      "name": "firefox",
      "installed_versions": ["132.0.2"],
      "current_version": "133.0.3"
    }
  ]
}"#;
        let pkgs = parse_outdated(out);
        let got: Vec<(&str, &str, Option<&str>, Option<bool>)> = pkgs
            .iter()
            .map(|p| {
                (
                    p.name.as_str(),
                    p.version.as_str(),
                    p.extra.current_version.as_deref(),
                    p.extra.brew_cask,
                )
            })
            .collect();
        assert_eq!(
            got,
            vec![
                ("git", "2.47.1", Some("2.47.0"), Some(false)),
                ("openssl@3", "3.4.0_1", Some("3.4.0"), Some(false)),
                ("firefox", "133.0.3", Some("132.0.2"), Some(true)),
            ]
        );
        assert!(pkgs.iter().all(|p| p.installed));
        assert!(parse_outdated(br#"{"formulae":[],"casks":[]}"#).is_empty());
        assert!(parse_outdated(b"").is_empty());
    }
}
