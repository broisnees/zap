use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
use colored::Colorize;
use futures::StreamExt;
use serde::Deserialize;
use std::collections::HashSet;
use std::process::{Command, Stdio};
use std::sync::OnceLock;

use super::util::{self, command_exists};
use super::{
    bootstrap::{ensure_tool, BootstrapTarget},
    InstallResult, Package, PackageExtra, PackageManager,
};

/// pip package manager backend for Python packages.
///
/// What "install a Python package" means depends on the interpreter:
/// - inside a virtualenv/conda env: plain `pip install` into that env;
/// - on an OS-managed Python (PEP 668 — Debian/Ubuntu 23.04+, Fedora 38+,
///   Arch, Homebrew…): pip refuses to touch it, so command-line apps go
///   through **pipx** (one isolated env per app) and system libraries are left
///   to the OS package manager;
/// - anywhere else: `pip install --user`.
pub struct PipBackend {
    client: reqwest::Client,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PyMode {
    Venv,
    Managed,
    User,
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

/// One row of `pip list --format=json`.
#[derive(Debug, Deserialize)]
struct PipListed {
    name: String,
    version: String,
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
            .user_agent(concat!("zap/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(std::time::Duration::from_secs(10))
            .timeout(std::time::Duration::from_secs(20))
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

    /// Detected once per run (one interpreter start), then cached.
    fn mode() -> PyMode {
        static MODE: OnceLock<PyMode> = OnceLock::new();
        *MODE.get_or_init(|| {
            if std::env::var_os("VIRTUAL_ENV").is_some() || std::env::var_os("CONDA_PREFIX").is_some() {
                return PyMode::Venv;
            }
            let Some(python) = detect_python_command() else { return PyMode::User };
            const PROBE: &str = "import os,sys,sysconfig\n\
                print('venv' if sys.prefix != sys.base_prefix else \
                ('managed' if os.path.isfile(os.path.join(sysconfig.get_path('stdlib'), 'EXTERNALLY-MANAGED')) else 'user'))";
            let out = Command::new(python).args(["-c", PROBE]).stderr(Stdio::null()).output();
            match out.as_ref().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()) {
                Ok(m) if m == "venv" => PyMode::Venv,
                Ok(m) if m == "managed" => PyMode::Managed,
                _ => PyMode::User,
            }
        })
    }

    /// `pip list --format=json [extra]` → (name, version).
    fn pip_list(extra: &[&str]) -> Vec<(String, String)> {
        let out = Command::new(Self::get_pip_cmd())
            .args(["list", "--format=json", "--disable-pip-version-check"])
            .args(extra)
            .stderr(Stdio::null())
            .output();
        match out {
            Ok(o) if o.status.success() => serde_json::from_slice::<Vec<PipListed>>(&o.stdout)
                .map(|rows| rows.into_iter().map(|r| (r.name, r.version)).collect())
                .unwrap_or_default(),
            _ => Vec::new(),
        }
    }

    /// Apps installed with pipx → (name, version). Empty without pipx.
    fn pipx_list() -> Vec<(String, String)> {
        if !command_exists("pipx") {
            return Vec::new();
        }
        Command::new("pipx")
            .args(["list", "--json"])
            .stderr(Stdio::null())
            .output()
            .map(|o| parse_pipx_list(&String::from_utf8_lossy(&o.stdout)))
            .unwrap_or_default()
    }

    async fn latest_on_pypi(&self, name: &str) -> Option<String> {
        let url = format!("https://pypi.org/pypi/{name}/json");
        let resp = self.client.get(&url).send().await.ok()?;
        if !resp.status().is_success() {
            return None;
        }
        resp.json::<PyPISearchResult>().await.ok().map(|r| r.info.version)
    }

    /// Outdated pipx apps: their versions come from `pipx list --json` (one
    /// process); latest versions from PyPI, 8 requests in flight.
    async fn pipx_outdated(&self) -> Vec<Package> {
        let apps = Self::pipx_list();
        futures::stream::iter(apps)
            .map(|(name, have)| async move {
                let latest = self.latest_on_pypi(&name).await?;
                util::is_newer(&latest, &have).then(|| {
                    let mut p = Package::new(name, latest);
                    p.installed = true;
                    p.extra.current_version = Some(have);
                    p.extra.origin = Some("pipx".into());
                    p
                })
            })
            .buffer_unordered(8)
            .filter_map(|p| async move { p })
            .collect()
            .await
    }

    fn pip_outdated(extra: &[&str]) -> Result<Vec<Package>> {
        let output = Command::new(Self::get_pip_cmd())
            .args(["list", "--outdated", "--format=json", "--disable-pip-version-check"])
            .args(extra)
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

    async fn search_pypi(&self, query: &str) -> Result<Vec<Package>> {
        // PyPI has no search API any more; look the name up directly.
        let url = format!("https://pypi.org/pypi/{}/json", query);

        if let Ok(response) = self.client.get(&url).send().await {
            if response.status().is_success() {
                if let Ok(result) = response.json::<PyPISearchResult>().await {
                    return Ok(vec![pypi_package(result.info)]);
                }
            }
        }
        Ok(vec![])
    }

    fn installed_names(&self) -> HashSet<String> {
        self.list_installed()
            .unwrap_or_default()
            .into_iter()
            .map(|(n, _)| normalize(&n))
            .collect()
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
        if !packages.is_empty() {
            let installed = self.installed_names();
            for pkg in &mut packages {
                pkg.installed = installed.contains(&normalize(&pkg.name));
            }
        }
        Ok(packages)
    }

    async fn info(&self, packages: &[&str]) -> Result<Vec<Package>> {
        let names: Vec<String> = packages.iter().map(|s| s.to_string()).collect();
        let found: Vec<Package> = futures::stream::iter(names)
            .map(|name| async move {
                let url = format!("https://pypi.org/pypi/{name}/json");
                let resp = self.client.get(&url).send().await.ok()?;
                if !resp.status().is_success() {
                    return None;
                }
                resp.json::<PyPISearchResult>().await.ok().map(|r| pypi_package(r.info))
            })
            .buffered(8)
            .filter_map(|p| async move { p })
            .collect()
            .await;

        if found.is_empty() {
            return Ok(found);
        }
        let installed = self.installed_names();
        Ok(found
            .into_iter()
            .map(|mut p| {
                p.installed = installed.contains(&normalize(&p.name));
                p
            })
            .collect())
    }

    async fn install(&self, packages: &[Package]) -> Result<Vec<InstallResult>> {
        let names: Vec<&str> = packages.iter().map(|p| p.name.as_str()).collect();
        if names.is_empty() {
            return Ok(vec![]);
        }
        let pip = Self::get_pip_cmd();

        match Self::mode() {
            PyMode::Venv => {
                println!("--> Installing into the active virtualenv...");
                let mut args = vec!["install"];
                args.extend(names.iter().copied());
                let status = util::run_inherit(pip, &args)?;
                Ok(util::batch_results(&names, &status, "pip install"))
            }
            PyMode::User => {
                println!("--> Installing for your user (pip --user)...");
                let mut args = vec!["install", "--user"];
                args.extend(names.iter().copied());
                let status = util::run_inherit(pip, &args)?;
                Ok(util::batch_results(&names, &status, "pip install"))
            }
            PyMode::Managed => {
                println!(
                    "{} this Python is managed by your OS (PEP 668): installing apps with pipx",
                    "·".bright_black()
                );
                ensure_tool(BootstrapTarget::Pipx)?;
                let mut results = Vec::new();
                for name in names {
                    let status = util::run_inherit("pipx", &["install", name])?;
                    results.push(InstallResult {
                        package: name.to_string(),
                        success: status.success(),
                        message: (!status.success()).then(|| {
                            format!(
                                "pipx install failed. If {name} is a library (no command), install it in a \
                                 virtualenv: python3 -m venv .venv && . .venv/bin/activate && zap pip install {name}"
                            )
                        }),
                    });
                }
                warn_if_bin_not_on_path();
                Ok(results)
            }
        }
    }

    fn is_installed(&self, package: &str) -> Result<bool> {
        Ok(self.installed_names().contains(&normalize(package)))
    }

    /// Venv: the env's packages. OS-managed: your pipx apps plus anything in
    /// your user site — not the OS's own Python libraries. Otherwise: all.
    fn list_installed(&self) -> Result<Vec<(String, String)>> {
        Ok(match Self::mode() {
            PyMode::Venv | PyMode::User => Self::pip_list(&[]),
            PyMode::Managed => {
                let mut all = Self::pipx_list();
                all.extend(Self::pip_list(&["--user"]));
                all
            }
        })
    }

    async fn check_updates(&self) -> Result<Vec<Package>> {
        match Self::mode() {
            PyMode::Venv | PyMode::User => Self::pip_outdated(&[]),
            PyMode::Managed => {
                // `pip list --outdated` here would list the OS's own Python
                // libraries (python3-* packages); upgrading those with pip
                // shadows and can break them. Only report what's ours.
                let user = Self::pip_outdated(&["--user"]).unwrap_or_default();
                let mut all = self.pipx_outdated().await;
                all.extend(user);
                Ok(all)
            }
        }
    }

    async fn update(&self, packages: &[Package]) -> Result<Vec<InstallResult>> {
        let mode = Self::mode();
        let targets: Vec<Package> = if packages.is_empty() {
            self.check_updates().await?
        } else {
            packages.to_vec()
        };
        if targets.is_empty() {
            return Ok(vec![]);
        }

        let (pipx, pip): (Vec<&Package>, Vec<&Package>) = targets
            .iter()
            .partition(|p| p.extra.origin.as_deref() == Some("pipx"));
        let mut results = Vec::new();

        for p in pipx {
            let status = util::run_inherit("pipx", &["upgrade", &p.name])?;
            results.extend(util::batch_results(&[&p.name], &status, "pipx upgrade"));
        }

        if !pip.is_empty() {
            let names: Vec<&str> = pip.iter().map(|p| p.name.as_str()).collect();
            let mut args = vec!["install", "--upgrade"];
            match mode {
                PyMode::Venv => {}
                PyMode::User => args.push("--user"),
                // These already live in your user site (we only list --user
                // ones here); pip needs the override to touch them at all.
                PyMode::Managed => args.extend(["--user", "--break-system-packages"]),
            }
            args.extend(names.iter().copied());
            let status = util::run_inherit(Self::get_pip_cmd(), &args)
                .context("Failed to run pip upgrade")?;
            results.extend(util::batch_results(&names, &status, "pip upgrade"));
        }
        Ok(results)
    }

    async fn remove(&self, packages: &[String]) -> Result<Vec<InstallResult>> {
        if packages.is_empty() {
            return Ok(vec![]);
        }
        let mode = Self::mode();
        let pipx_apps: HashSet<String> = if mode == PyMode::Managed {
            Self::pipx_list().into_iter().map(|(n, _)| normalize(&n)).collect()
        } else {
            HashSet::new()
        };

        let mut results = Vec::new();
        let mut via_pip = Vec::new();
        for name in packages {
            if pipx_apps.contains(&normalize(name)) {
                let status = util::run_inherit("pipx", &["uninstall", name])?;
                results.extend(util::batch_results(&[name], &status, "pipx uninstall"));
            } else {
                via_pip.push(name.as_str());
            }
        }

        if !via_pip.is_empty() {
            let mut args = vec!["uninstall", "-y"];
            if mode == PyMode::Managed {
                args.push("--break-system-packages");
            }
            args.extend(via_pip.iter().copied());
            let status = util::run_inherit(Self::get_pip_cmd(), &args)
                .context("Failed to run pip uninstall")?;
            results.extend(util::batch_results(&via_pip, &status, "pip uninstall"));
        }
        Ok(results)
    }
}

fn pypi_package(info: PyPIInfo) -> Package {
    Package {
        name: info.name,
        version: info.version,
        description: info.summary,
        popularity: 0.0,
        installed: false,
        maintainer: info.author,
        url: info.home_page.or(info.project_url),
        extra: PackageExtra {
            license: info.license.map(|l| vec![l]).unwrap_or_default(),
            ..Default::default()
        },
    }
}

/// PEP 503 name normalisation: `Foo_Bar.baz` → `foo-bar-baz`.
fn normalize(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut dash = false;
    for c in name.chars() {
        if matches!(c, '-' | '_' | '.') {
            if !dash {
                out.push('-');
            }
            dash = true;
        } else {
            out.push(c.to_ascii_lowercase());
            dash = false;
        }
    }
    out
}

fn warn_if_bin_not_on_path() {
    let Some(home) = directories::BaseDirs::new().map(|d| d.home_dir().to_path_buf()) else {
        return;
    };
    let bin = std::env::var_os("PIPX_BIN_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| home.join(".local").join("bin"));
    let on_path = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).any(|d| d == bin))
        .unwrap_or(false);
    if !on_path {
        println!(
            "{} {} is not on your PATH; run {} once to add it",
            "!".yellow(),
            bin.display(),
            "pipx ensurepath".cyan()
        );
    }
}

/// `pipx list --json` → (app, version).
fn parse_pipx_list(stdout: &str) -> Vec<(String, String)> {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(stdout) else { return vec![] };
    let Some(venvs) = v.get("venvs").and_then(|v| v.as_object()) else { return vec![] };
    venvs
        .iter()
        .filter_map(|(name, venv)| {
            let main = venv.get("metadata")?.get("main_package")?;
            let pkg = main.get("package").and_then(|p| p.as_str()).unwrap_or(name);
            let ver = main.get("package_version")?.as_str()?;
            Some((pkg.to_string(), ver.to_string()))
        })
        .collect()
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
            pkg.extra.origin = Some("pip".into());
            pkg
        })
        .collect())
}

fn detect_python_command() -> Option<&'static str> {
    ["python3", "python", "py"].into_iter().find(|&cmd| command_exists(cmd))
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

    #[test]
    fn parses_pipx_list_json() {
        let out = r#"{"pipx_spec_version": "0.1", "venvs": {
            "httpie": {"metadata": {"main_package": {"package": "httpie", "package_version": "3.2.4", "apps": ["http"]}}},
            "black": {"metadata": {"main_package": {"package": "black", "package_version": "24.1.0"}}}
        }}"#;
        let mut apps = parse_pipx_list(out);
        apps.sort();
        assert_eq!(
            apps,
            vec![("black".into(), "24.1.0".into()), ("httpie".into(), "3.2.4".into())]
        );
        assert!(parse_pipx_list("not json").is_empty());
    }

    #[test]
    fn normalizes_names() {
        assert_eq!(normalize("Foo_Bar.baz"), "foo-bar-baz");
        assert_eq!(normalize("a--b"), "a-b");
    }
}
