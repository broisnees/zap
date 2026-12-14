use anyhow::Result;
use colored::Colorize;
use futures::StreamExt;
use std::collections::HashMap;
use std::sync::Arc;

use super::{detect_available_package_managers, InstallResult, Package, PackageManager};

/// Detected package type for a given package name
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PackageType {
    /// npm package (scoped `@x/y`, or `x/y` that isn't a Go/Deno path)
    Npm,
    /// Go module path
    Go,
    /// Unknown - will try all backends
    Unknown,
}

/// Detect the likely package type from a package name
pub fn detect_package_type(name: &str) -> PackageType {
    const GO_HOSTS: [&str; 3] = ["github.com/", "golang.org/", "gopkg.in/"];
    if GO_HOSTS.iter().any(|h| name.starts_with(h)) {
        return PackageType::Go;
    }
    if name.starts_with('@') || (name.contains('/') && !name.starts_with("deno.land/")) {
        return PackageType::Npm;
    }
    if name.starts_with("deno.land/") {
        return PackageType::Npm; // npm first, deno handles deno.land paths
    }
    PackageType::Unknown
}

/// Native managers first, then universal ones, AUR last among system sources
/// (pacman must win over AUR so repo packages never get built from source).
const SYSTEM_ORDER: [&str; 12] = [
    "pacman", "apt", "dnf", "zypper", "pkg", "brew", "winget", "scoop", "choco", "flatpak", "snap",
    "aur",
];
const LANGUAGE_ORDER: [&str; 6] = ["npm", "pip", "cargo", "go", "deno", "pub"];

/// Multi-backend manager that can search across all available package managers
pub struct MultiBackend {
    backends: Vec<(String, Arc<dyn PackageManager>)>,
}

impl MultiBackend {
    /// Create a new multi-backend manager with all available package managers
    pub fn new() -> Result<Self> {
        let available = detect_available_package_managers();
        let mut backends = Vec::new();

        // Init quietly — a backend that fails to construct is simply skipped.
        for backend_id in available {
            if let Ok(backend) = create_backend_by_id(backend_id) {
                backends.push((backend_id.to_string(), backend));
            }
        }

        if backends.is_empty() {
            anyhow::bail!("No package managers could be initialized");
        }

        Ok(Self { backends })
    }

    /// Get a specific backend by ID
    pub fn get_backend(&self, id: &str) -> Option<&Arc<dyn PackageManager>> {
        self.backends.iter().find(|(bid, _)| bid == id).map(|(_, b)| b)
    }

    pub fn any_needs_root(&self) -> bool {
        self.backends.iter().any(|(_, b)| b.needs_root())
    }

    /// Backends to try for `name`, best first.
    fn candidates(&self, name: &str) -> Vec<&str> {
        let order: Vec<&str> = match detect_package_type(name) {
            PackageType::Npm => vec!["npm", "deno"],
            PackageType::Go => vec!["go"],
            PackageType::Unknown => SYSTEM_ORDER.iter().chain(LANGUAGE_ORDER.iter()).copied().collect(),
        };
        let mut ids: Vec<&str> = order
            .into_iter()
            .filter(|id| self.get_backend(id).is_some())
            .collect();
        // Anything available we didn't list (e.g. a new backend) goes last.
        for (id, _) in &self.backends {
            if !ids.contains(&id.as_str()) && !matches!(id.as_str(), "dockerhub" | "zsh") {
                ids.push(id.as_str());
            }
        }
        ids
    }

    /// Find which backend provides each package. Every (package, backend)
    /// lookup runs concurrently — the old code asked one backend at a time,
    /// so a package only npm had waited on every system manager first.
    async fn resolve(&self, names: &[String]) -> Vec<(String, Option<(String, Vec<Package>)>)> {
        let mut jobs = Vec::new();
        for name in names {
            for id in self.candidates(name) {
                if let Some(backend) = self.get_backend(id) {
                    jobs.push((name.clone(), id.to_string(), Arc::clone(backend)));
                }
            }
        }

        let found: HashMap<(String, String), Vec<Package>> = futures::stream::iter(jobs)
            .map(|(name, id, backend)| {
                tokio::spawn(async move {
                    let res = backend.info(&[name.as_str()]).await;
                    (name, id, res)
                })
            })
            .buffer_unordered(16)
            .filter_map(|joined| async move {
                let (name, id, res) = joined.ok()?;
                let mut pkgs = res.ok()?;
                // AUR records without a snapshot URL live in the repos.
                if id == "aur" {
                    pkgs.retain(|p| p.extra.aur_url_path.is_some());
                }
                (!pkgs.is_empty()).then(|| ((name, id), pkgs))
            })
            .collect()
            .await;

        names
            .iter()
            .map(|name| {
                let pick = self.candidates(name).into_iter().find_map(|id| {
                    found
                        .get(&(name.clone(), id.to_string()))
                        .map(|p| (id.to_string(), p.clone()))
                });
                (name.clone(), pick)
            })
            .collect()
    }

    /// Install packages, automatically detecting which backend to use for each
    pub async fn install_auto(&self, package_names: Vec<String>) -> Result<Vec<InstallResult>> {
        let mut all_results = Vec::new();
        let mut by_backend: Vec<(String, Vec<Package>)> = Vec::new();

        let spinner = spinner(&format!(
            "finding {} across {} package managers…",
            package_names.len(),
            self.backends.len()
        ));
        let resolved = self.resolve(&package_names).await;
        spinner.finish_and_clear();

        for (name, pick) in resolved {
            match pick {
                Some((id, mut pkgs)) => {
                    println!(
                        "{} {} {}",
                        "→".magenta().bold(),
                        name.cyan().bold(),
                        format!("({id})").bright_black()
                    );
                    pkgs.truncate(1);
                    match by_backend.iter_mut().find(|(b, _)| *b == id) {
                        Some((_, list)) => list.append(&mut pkgs),
                        None => by_backend.push((id, pkgs)),
                    }
                }
                None => all_results.push(InstallResult {
                    package: name.clone(),
                    success: false,
                    message: Some(format!("'{name}' not found in any package manager")),
                }),
            }
        }

        // Installs run one manager at a time: they share the terminal (and
        // sometimes a lock), and their output must stay readable.
        for (backend_id, packages) in by_backend {
            let Some(backend) = self.get_backend(&backend_id) else { continue };
            let results = match backend.install(&packages).await {
                Ok(r) => r,
                Err(e) => packages
                    .iter()
                    .map(|p| InstallResult {
                        package: p.name.clone(),
                        success: false,
                        message: Some(format!("{backend_id}: {e}")),
                    })
                    .collect(),
            };

            // AUR build failed but the repos have it: install from pacman.
            if backend_id == "aur" {
                if let Some(pacman) = self.get_backend("pacman") {
                    for r in &results {
                        if r.success {
                            continue;
                        }
                        if let Ok(pkgs) = pacman.info(&[r.package.as_str()]).await {
                            if !pkgs.is_empty() {
                                println!("{} retrying {} via pacman", "→".magenta().bold(), r.package);
                                if let Ok(mut fb) = pacman.install(&pkgs).await {
                                    all_results.append(&mut fb);
                                    continue;
                                }
                            }
                        }
                    }
                    all_results.extend(results.into_iter().filter(|r| r.success));
                    continue;
                }
            }
            all_results.extend(results);
        }

        Ok(all_results)
    }

    /// Check every manager for updates at the same time.
    /// Returns (backend id, display name, updates or error) in a stable order.
    pub async fn check_all(&self) -> Vec<(String, String, Result<Vec<Package>, String>)> {
        // AUR's check already covers the pacman repos; checking both would
        // run two syncs and list repo packages twice.
        let skip_pacman = self.get_backend("aur").is_some();
        let targets: Vec<(String, Arc<dyn PackageManager>)> = self
            .backends
            .iter()
            .filter(|(id, _)| !matches!(id.as_str(), "dockerhub" | "zsh"))
            .filter(|(id, _)| !(skip_pacman && id == "pacman"))
            .map(|(id, b)| (id.clone(), Arc::clone(b)))
            .collect();

        let spinner = spinner(&format!("checking {} package managers…", targets.len()));
        let handles: Vec<_> = targets
            .into_iter()
            .map(|(id, b)| {
                tokio::spawn(async move {
                    let name = b.name().to_string();
                    let res = b.check_updates().await.map_err(|e| format!("{e:#}"));
                    (id, name, res)
                })
            })
            .collect();
        let mut out = Vec::new();
        for h in futures::future::join_all(handles).await {
            if let Ok(r) = h {
                out.push(r);
            }
        }
        spinner.finish_and_clear();
        out
    }
}

fn spinner(msg: &str) -> indicatif::ProgressBar {
    let pb = indicatif::ProgressBar::new_spinner();
    if let Ok(style) = indicatif::ProgressStyle::with_template("{spinner:.cyan} {msg}") {
        pb.set_style(style);
    }
    pb.set_message(msg.to_string());
    pb.enable_steady_tick(std::time::Duration::from_millis(100));
    pb
}

/// Create a backend by its ID string
pub fn create_backend_by_id(id: &str) -> Result<Arc<dyn PackageManager>> {
    match id {
        "apt" => Ok(Arc::new(super::apt::AptBackend::new()?)),
        "aur" => Ok(Arc::new(super::aur::AurBackend::new()?)),
        "brew" => Ok(Arc::new(super::brew::BrewBackend::new()?)),
        "winget" => Ok(Arc::new(super::winget::WingetBackend::new()?)),
        "scoop" => Ok(Arc::new(super::scoop::ScoopBackend::new()?)),
        "choco" => Ok(Arc::new(super::choco::ChocoBackend::new()?)),
        "dnf" => Ok(Arc::new(super::dnf::DnfBackend::new()?)),
        "pacman" => Ok(Arc::new(super::pacman::PacmanBackend::new()?)),
        "pkg" => Ok(Arc::new(super::pkg::PkgBackend::new()?)),
        "zypper" => Ok(Arc::new(super::zypper::ZypperBackend::new()?)),
        "flatpak" => Ok(Arc::new(super::flatpak::FlatpakBackend::new()?)),
        "snap" => Ok(Arc::new(super::snap::SnapBackend::new()?)),
        "cargo" => Ok(Arc::new(super::cargo::CargoBackend::new()?)),
        "go" => Ok(Arc::new(super::go::GoBackend::new()?)),
        "pip" => Ok(Arc::new(super::pip::PipBackend::new()?)),
        "npm" => Ok(Arc::new(super::npm::NpmBackend::new()?)),
        "deno" => Ok(Arc::new(super::deno::DenoBackend::new()?)),
        "pub" => Ok(Arc::new(super::r#pub::PubBackend::new()?)),
        "dockerhub" => Ok(Arc::new(super::dockerhub::DockerhubBackend::new()?)),
        "zsh" => Ok(Arc::new(super::zsh::ZshBackend::new()?)),
        _ => anyhow::bail!("Unknown backend: {}", id),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_package_types() {
        assert_eq!(detect_package_type("@types/node"), PackageType::Npm);
        assert_eq!(detect_package_type("github.com/x/y"), PackageType::Go);
        assert_eq!(detect_package_type("ripgrep"), PackageType::Unknown);
    }
}
