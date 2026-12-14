use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
use serde::Deserialize;
use std::process::{Command, Stdio};

use super::util::{self, command_exists};
use super::{
    bootstrap::{ensure_tool, BootstrapTarget},
    InstallResult, Package, PackageExtra, PackageManager,
};

/// pip package manager backend for Python packages
pub struct PipBackend {
    client: reqwest::Client,
}

#[derive(Debug, Deserialize)]
struct PyPISearchResult {
    info: PyPIInfo,
}

/// One row of `pip list --outdated --format=json`.
#[derive(Debug, Deserialize)]
struct PipOutdated {
    name: String,
    version: String,
    latest_version: String,
}

#[derive(Debug, Deserialize)]
struct PyPIInfo {
    name: String,
    version: String,
    summary: Option<String>,
    author: Option<String>,
    home_page: Option<String>,
    project_url: Option<String>,
    license: Option<String>,
}

impl PipBackend {
    pub fn new() -> Result<Self> {
        ensure_tool(BootstrapTarget::Python)?;

        if !command_exists("pip") && !command_exists("pip3") {
            install_pip_with_python()
                .context("pip is not available and installation via python failed")?;
        }

        if !command_exists("pip") && !command_exists("pip3") {
            anyhow::bail!("pip is not available on this system");
        }

        let client = reqwest::Client::builder()
            .user_agent("zap/0.1.0")
            .build()
            .context("Failed to create HTTP client")?;

        Ok(Self { client })
    }

    fn get_pip_cmd() -> &'static str {
        if command_exists("pip3") {
            "pip3"
        } else {
            "pip"
        }
    }

    async fn search_pypi(&self, query: &str) -> Result<Vec<Package>> {
        // PyPI's search API was deprecated, so we use the JSON API for specific packages
        // For search, we'll try the package directly or use pip search fallback
        let url = format!("https://pypi.org/pypi/{}/json", query);

        if let Ok(response) = self.client.get(&url).send().await {
            if response.status().is_success() {
                if let Ok(result) = response.json::<PyPISearchResult>().await {
                    return Ok(vec![Package {
                        name: result.info.name,
                        version: result.info.version,
                        description: result.info.summary,
                        popularity: 0.0,
                        installed: false,
                        maintainer: result.info.author,
                        url: result.info.home_page.or(result.info.project_url),
                        extra: PackageExtra {
                            license: result.info.license.map(|l| vec![l]).unwrap_or_default(),
                            ..Default::default()
                        },
                    }]);
                }
            }
        }

        // Fallback: search using pip index
        // Note: pip search is disabled on pypi.org, but we can try partial matches
        Ok(vec![])
    }

    fn parse_pip_list(&self, output: &str) -> Vec<(String, String)> {
        let mut packages = vec![];

        for line in output.lines() {
            // Skip header
            if line.starts_with("Package") || line.starts_with("-") || line.is_empty() {
                continue;
            }

            let parts: Vec<_> = line.split_whitespace().collect();
            if parts.len() >= 2 {
                packages.push((parts[0].to_string(), parts[1].to_string()));
            }
        }

        packages
    }
}

#[async_trait]
impl PackageManager for PipBackend {
    fn name(&self) -> &str {
        "pip (Python)"
    }

    fn id(&self) -> &str {
        "pip"
    }

    async fn search(&self, query: &str) -> Result<Vec<Package>> {
        if query.len() < 2 {
            return Ok(vec![]);
        }

        let mut packages = self.search_pypi(query).await?;

        // Check which are installed
        for pkg in &mut packages {
            pkg.installed = self.is_installed(&pkg.name).unwrap_or(false);
        }

        Ok(packages)
    }

    async fn info(&self, packages: &[&str]) -> Result<Vec<Package>> {
        let mut results = vec![];

        for pkg_name in packages {
            let url = format!("https://pypi.org/pypi/{}/json", pkg_name);

            if let Ok(response) = self.client.get(&url).send().await {
                if response.status().is_success() {
                    if let Ok(result) = response.json::<PyPISearchResult>().await {
                        let mut pkg = Package {
                            name: result.info.name,
                            version: result.info.version,
                            description: result.info.summary,
                            popularity: 0.0,
                            installed: false,
                            maintainer: result.info.author,
                            url: result.info.home_page.or(result.info.project_url),
                            extra: PackageExtra {
                                license: result.info.license.map(|l| vec![l]).unwrap_or_default(),
                                ..Default::default()
                            },
                        };
                        pkg.installed = self.is_installed(&pkg.name)?;
                        results.push(pkg);
                    }
                }
            }
        }

        Ok(results)
    }

    async fn install(&self, packages: &[Package]) -> Result<Vec<InstallResult>> {
        let mut results = vec![];
        let pkg_names: Vec<&str> = packages.iter().map(|p| p.name.as_str()).collect();

        if pkg_names.is_empty() {
            return Ok(results);
        }

        // Check if we're in a project directory (has requirements.txt or pyproject.toml)
        let is_project = std::path::Path::new("requirements.txt").exists() 
            || std::path::Path::new("pyproject.toml").exists();
        
        let pip_cmd = Self::get_pip_cmd();
        
        let status = if is_project {
            println!("--> Installing packages locally (project dependencies)...");
            // Install to current directory or virtual environment
            Command::new(pip_cmd)
                .args(["install"])
                .args(&pkg_names)
                .stdin(Stdio::inherit())
                .stdout(Stdio::inherit())
                .stderr(Stdio::inherit())
                .status()
                .context("Failed to run pip install")?
        } else {
            println!("--> Installing packages locally (user directory)...");
            // Install to user directory (not system-wide)
            Command::new(pip_cmd)
                .args(["install", "--user"])
                .args(&pkg_names)
                .stdin(Stdio::inherit())
                .stdout(Stdio::inherit())
                .stderr(Stdio::inherit())
                .status()
                .context("Failed to run pip install")?
        };

        let success = status.success();
        for pkg in packages {
            results.push(InstallResult {
                package: pkg.name.clone(),
                success,
                message: if success {
                    None
                } else {
                    Some("pip install failed".to_string())
                },
            });
        }

        Ok(results)
    }

    fn is_installed(&self, package: &str) -> Result<bool> {
        let pip_cmd = Self::get_pip_cmd();
        let output = Command::new(pip_cmd)
            .args(["show", package])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?;

        Ok(output.success())
    }

    fn list_installed(&self) -> Result<Vec<(String, String)>> {
        let pip_cmd = Self::get_pip_cmd();
        let output = Command::new(pip_cmd)
            .args(["list", "--format=columns"])
            .output()?;

        if !output.status.success() {
            return Ok(vec![]);
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        Ok(self.parse_pip_list(&stdout))
    }

    async fn check_updates(&self) -> Result<Vec<Package>> {
        let pip_cmd = Self::get_pip_cmd();
        let output = Command::new(pip_cmd)
            .args(["list", "--outdated", "--format=json"])
            .output()
            .context("Failed to check for updates")?;

        if !output.status.success() {
            anyhow::bail!(
                "pip list --outdated failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }

        parse_outdated_json(&String::from_utf8_lossy(&output.stdout))
    }

    async fn update(&self, packages: &[Package]) -> Result<Vec<InstallResult>> {
        let pip_cmd = Self::get_pip_cmd();

        let names: Vec<String> = if packages.is_empty() {
            println!("--> Updating all pip packages...");
            self.check_updates()
                .await?
                .into_iter()
                .map(|p| p.name)
                .collect()
        } else {
            packages.iter().map(|p| p.name.clone()).collect()
        };

        if names.is_empty() {
            return Ok(vec![]);
        }

        let mut args = vec!["install", "--user", "--upgrade"];
        args.extend(names.iter().map(String::as_str));

        let status = util::run_inherit(pip_cmd, &args).context("Failed to run pip upgrade")?;
        Ok(util::batch_results(&names, &status, "pip upgrade"))
    }

    async fn remove(&self, packages: &[String]) -> Result<Vec<InstallResult>> {
        if packages.is_empty() {
            return Ok(vec![]);
        }

        let mut args = vec!["uninstall", "-y"];
        args.extend(packages.iter().map(String::as_str));

        let status = util::run_inherit(Self::get_pip_cmd(), &args)
            .context("Failed to run pip uninstall")?;
        Ok(util::batch_results(packages, &status, "pip uninstall"))
    }
}

/// Parse `pip list --outdated --format=json`:
/// `[{"name", "version", "latest_version", "latest_filetype"}]`.
fn parse_outdated_json(stdout: &str) -> Result<Vec<Package>> {
    let stdout = stdout.trim();
    if stdout.is_empty() {
        return Ok(vec![]);
    }
    let rows: Vec<PipOutdated> =
        serde_json::from_str(stdout).context("Failed to parse pip list --outdated JSON")?;
    Ok(rows
        .into_iter()
        .map(|row| {
            let mut pkg = Package::new(row.name, row.latest_version);
            pkg.installed = true;
            pkg.extra.current_version = Some(row.version);
            pkg
        })
        .collect())
}

fn detect_python_command() -> Option<&'static str> {
    for cmd in ["python3", "python", "py"] {
        if command_exists(cmd) {
            return Some(cmd);
        }
    }
    None
}

fn install_pip_with_python() -> Result<()> {
    let python_cmd = detect_python_command()
        .ok_or_else(|| anyhow!("Python executable not found to install pip"))?;

    println!("--> Attempting to install pip via `{}`...", python_cmd);

    let status = Command::new(python_cmd)
        .args(["-m", "ensurepip", "--upgrade"])
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .context("Failed to run python ensurepip")?;

    if !status.success() {
        anyhow::bail!("python ensurepip failed with status {:?}", status.code());
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_outdated_json() {
        let out = r#"[{"name": "attrs", "version": "23.2.0", "latest_version": "26.1.0", "latest_filetype": "wheel"}, {"name": "Babel", "version": "2.10.3", "latest_version": "2.19.0", "latest_filetype": "wheel"}]"#;
        let pkgs = parse_outdated_json(out).unwrap();
        let got: Vec<(&str, &str, Option<&str>)> = pkgs
            .iter()
            .map(|p| (p.name.as_str(), p.version.as_str(), p.extra.current_version.as_deref()))
            .collect();
        assert_eq!(
            got,
            vec![
                ("attrs", "26.1.0", Some("23.2.0")),
                ("Babel", "2.19.0", Some("2.10.3")),
            ]
        );
        assert!(pkgs.iter().all(|p| p.installed));
        assert!(parse_outdated_json("[]").unwrap().is_empty());
        assert!(parse_outdated_json("").unwrap().is_empty());
    }
}
