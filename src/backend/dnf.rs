use anyhow::{Context, Result};
use async_trait::async_trait;
use std::collections::{HashMap, HashSet};
use std::process::{Command, Stdio};

use super::sudo;
use super::util::{self, command_exists};
use super::{InstallResult, Package, PackageExtra, PackageManager};

/// Let dnf fetch several packages at once (default is 3).
const PARALLEL_DOWNLOADS: &str = "--setopt=max_parallel_downloads=10";

/// Search results kept before the (batched) version/installed lookups.
const SEARCH_LIMIT: usize = 30;

/// DNF package manager backend for Fedora/RHEL
pub struct DnfBackend;

impl DnfBackend {
    pub fn new() -> Result<Self> {
        // Verify dnf is available
        if !command_exists("dnf") {
            anyhow::bail!("DNF is not available on this system");
        }
        Ok(Self)
    }

    fn parse_dnf_search(&self, output: &str) -> Vec<Package> {
        let mut packages = vec![];
        let mut current_name = String::new();
        let mut current_summary = String::new();

        for line in output.lines() {
            // Skip headers and separators
            if line.starts_with("===") || line.starts_with("Last metadata") || line.is_empty() {
                continue;
            }

            // Package name lines don't start with whitespace
            if !line.starts_with(' ') && !line.starts_with('\t') {
                // Save previous package
                if !current_name.is_empty() {
                    let (name, version) = self.parse_package_name(&current_name);
                    packages.push(Package {
                        name,
                        version,
                        description: if current_summary.is_empty() {
                            None
                        } else {
                            Some(current_summary.clone())
                        },
                        popularity: 0.0,
                        installed: false,
                        maintainer: None,
                        url: None,
                        extra: PackageExtra::default(),
                    });
                }

                // Parse new package name (format: "name.arch : summary" or "name-version.arch : summary")
                if let Some((pkg_part, summary)) = line.split_once(':') {
                    current_name = pkg_part.trim().to_string();
                    current_summary = summary.trim().to_string();
                } else {
                    current_name = line.trim().to_string();
                    current_summary.clear();
                }
            } else {
                // Continuation of summary
                current_summary.push(' ');
                current_summary.push_str(line.trim());
            }
        }

        // Don't forget the last package
        if !current_name.is_empty() {
            let (name, version) = self.parse_package_name(&current_name);
            packages.push(Package {
                name,
                version,
                description: if current_summary.is_empty() {
                    None
                } else {
                    Some(current_summary)
                },
                popularity: 0.0,
                installed: false,
                maintainer: None,
                url: None,
                extra: PackageExtra::default(),
            });
        }

        packages
    }

    fn parse_package_name(&self, full_name: &str) -> (String, String) {
        // Remove architecture suffix (e.g., .x86_64, .noarch)
        let name = full_name
            .trim_end_matches(".x86_64")
            .trim_end_matches(".i686")
            .trim_end_matches(".noarch")
            .trim_end_matches(".aarch64");

        // Try to extract version if present in name (name-version format)
        // This is a simplification; real version parsing is more complex
        (name.to_string(), "".to_string())
    }

    fn parse_dnf_info(&self, output: &str) -> Option<Package> {
        let mut name = String::new();
        let mut version = String::new();
        let mut description = String::new();
        let mut url = None;
        let mut license = vec![];
        let mut in_description = false;

        for line in output.lines() {
            if in_description {
                if line.starts_with("             :")
                    || (line.starts_with(' ') && !line.contains(':'))
                {
                    description.push(' ');
                    description.push_str(line.trim().trim_start_matches(':').trim());
                    continue;
                } else {
                    in_description = false;
                }
            }

            if line.starts_with("Name") {
                if let Some((_, v)) = line.split_once(':') {
                    name = v.trim().to_string();
                }
            } else if line.starts_with("Version") {
                if let Some((_, v)) = line.split_once(':') {
                    version = v.trim().to_string();
                }
            } else if line.starts_with("Summary") || line.starts_with("Description") {
                if let Some((_, v)) = line.split_once(':') {
                    description = v.trim().to_string();
                    in_description = true;
                }
            } else if line.starts_with("URL") {
                if let Some((_, v)) = line.split_once(':') {
                    let u = v.trim();
                    if !u.is_empty() && u != "None" {
                        url = Some(format!(":{}", u)); // Re-add the : that was split
                                                       // Actually fix the URL parsing
                        if let Some((_, full_url)) = line.split_once(": ") {
                            url = Some(full_url.trim().to_string());
                        }
                    }
                }
            } else if line.starts_with("License") {
                if let Some((_, v)) = line.split_once(':') {
                    license = vec![v.trim().to_string()];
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
                license,
                ..Default::default()
            },
        })
    }
}

#[async_trait]
impl PackageManager for DnfBackend {
    fn name(&self) -> &str {
        "DNF (Fedora/RHEL)"
    }

    fn id(&self) -> &str {
        "dnf"
    }

    async fn search(&self, query: &str) -> Result<Vec<Package>> {
        if query.len() < 2 {
            return Ok(vec![]);
        }

        let output = Command::new("dnf")
            .args(["search", query])
            .output()
            .context("Failed to run dnf search")?;

        let stdout = String::from_utf8_lossy(&output.stdout);
        let mut packages = self.parse_dnf_search(&stdout);

        // Truncate before the lookups, then resolve versions and installed
        // state for all survivors with one `dnf info` and one `rpm -q`
        // (previously two processes per result, before truncating).
        packages.truncate(SEARCH_LIMIT);
        if packages.is_empty() {
            return Ok(packages);
        }

        let names: Vec<&str> = packages.iter().map(|p| p.name.as_str()).collect();
        let versions = dnf_info_versions(&names);
        let installed: HashSet<String> = rpm_installed_versions(&names).into_keys().collect();

        for pkg in &mut packages {
            if let Some(version) = versions.get(&pkg.name) {
                pkg.version = version.clone();
            }
            pkg.installed = installed.contains(&pkg.name);
        }

        Ok(packages)
    }

    async fn info(&self, packages: &[&str]) -> Result<Vec<Package>> {
        let mut results = vec![];

        for pkg_name in packages {
            let output = Command::new("dnf")
                .args(["info", pkg_name])
                .output()
                .context("Failed to run dnf info")?;

            if output.status.success() {
                let stdout = String::from_utf8_lossy(&output.stdout);
                if let Some(mut pkg) = self.parse_dnf_info(&stdout) {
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

        println!("--> Installing packages with dnf...");

        let mut args = vec!["dnf", "install", "-y", PARALLEL_DOWNLOADS];
        args.extend(pkg_names.iter().copied());

        let status = sudo::run_sudo(&args).context("Failed to run dnf install")?;
        Ok(util::batch_results(&pkg_names, &status, "dnf install"))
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
        let output = Command::new("dnf")
            .args(["check-update", "-q"])
            .output()
            .context("Failed to check for updates")?;

        // 100 = updates available, 0 = none, anything else is an error.
        match output.status.code() {
            Some(0) | Some(100) => {}
            _ => anyhow::bail!(
                "dnf check-update failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ),
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        let mut updates = parse_check_update(&stdout);

        // Installed versions for every candidate in a single rpm query.
        if !updates.is_empty() {
            let names: Vec<&str> = updates.iter().map(|p| p.name.as_str()).collect();
            let current = rpm_installed_versions(&names);
            for pkg in &mut updates {
                pkg.extra.current_version = current.get(&pkg.name).cloned();
            }
        }

        Ok(updates)
    }

    async fn update(&self, packages: &[Package]) -> Result<Vec<InstallResult>> {
        let names: Vec<&str> = packages.iter().map(|p| p.name.as_str()).collect();

        println!("--> Upgrading packages with dnf...");
        let mut args = vec!["dnf", "upgrade", "-y", PARALLEL_DOWNLOADS];
        args.extend(names.iter().copied());

        let status = sudo::run_sudo(&args).context("Failed to run dnf upgrade")?;
        let targets = if names.is_empty() { vec!["all"] } else { names };
        Ok(util::batch_results(&targets, &status, "dnf upgrade"))
    }

    async fn remove(&self, packages: &[String]) -> Result<Vec<InstallResult>> {
        if packages.is_empty() {
            return Ok(vec![]);
        }

        let mut args = vec!["dnf", "remove", "-y"];
        args.extend(packages.iter().map(String::as_str));

        let status = sudo::run_sudo(&args).context("Failed to run dnf remove")?;
        Ok(util::batch_results(packages, &status, "dnf remove"))
    }

    fn needs_root(&self) -> bool {
        true
    }
}

/// `Version` of each package in one `dnf info` call over many names.
/// When a package is both installed and available the first block (the
/// installed one) wins, matching the old per-package lookup.
fn dnf_info_versions(names: &[&str]) -> HashMap<String, String> {
    let output = Command::new("dnf").arg("info").arg("-q").args(names).output();
    match output {
        Ok(out) => parse_info_versions(&String::from_utf8_lossy(&out.stdout)),
        Err(_) => HashMap::new(),
    }
}

/// Map `Name` to the first `Version` that follows it, across many blocks.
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

/// Installed `version-release` of each of `names` that is installed, in one
/// `rpm -q` call (names that are not installed are simply absent).
fn rpm_installed_versions(names: &[&str]) -> HashMap<String, String> {
    let output = Command::new("rpm")
        .args(["-q", "--qf", "%{NAME} %{VERSION}-%{RELEASE}\n"])
        .args(names)
        .stderr(Stdio::null())
        .output();
    match output {
        Ok(out) => parse_rpm_versions(&String::from_utf8_lossy(&out.stdout)),
        Err(_) => HashMap::new(),
    }
}

/// Parse `NAME VERSION-RELEASE` lines. "package foo is not installed" lines
/// have more than two words and are skipped. With several installed
/// versions (kernels) the newest is kept.
fn parse_rpm_versions(stdout: &str) -> HashMap<String, String> {
    let mut versions: HashMap<String, String> = HashMap::new();
    for line in stdout.lines() {
        let mut parts = line.split_whitespace();
        let (Some(name), Some(version), None) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        versions
            .entry(name.to_string())
            .and_modify(|v| {
                if util::is_newer(version, v) {
                    *v = version.to_string();
                }
            })
            .or_insert_with(|| version.to_string());
    }
    versions
}

/// Parse `dnf check-update -q`: `name.arch  version  repo` rows, stopping at
/// the "Obsoleting Packages" section. Long names wrap onto their own line,
/// with version and repo on the next one.
fn parse_check_update(stdout: &str) -> Vec<Package> {
    let mut updates: Vec<Package> = Vec::new();
    let mut seen = HashSet::new();
    let mut pending: Option<&str> = None;

    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.to_ascii_lowercase().starts_with("obsoleting packages") {
            break;
        }
        let mut tokens: Vec<&str> = trimmed.split_whitespace().collect();
        match tokens.len() {
            1 if !line.starts_with(char::is_whitespace) => {
                pending = Some(tokens[0]);
                continue;
            }
            2 => {
                if let Some(name) = pending.take() {
                    tokens.insert(0, name);
                }
            }
            _ => {}
        }
        pending = None;

        let [full_name, version, _repo] = tokens[..] else {
            continue;
        };
        let Some((name, arch)) = full_name.rsplit_once('.') else {
            continue;
        };
        if name.is_empty()
            || arch.is_empty()
            || !version.starts_with(|c: char| c.is_ascii_digit())
        {
            continue;
        }
        // One row per arch (e.g. x86_64 + i686): `dnf upgrade name` covers both.
        if !seen.insert(name.to_string()) {
            continue;
        }

        let mut pkg = Package::new(name, version);
        pkg.installed = true;
        updates.push(pkg);
    }

    updates
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_check_update_with_obsoletes_and_wraps() {
        let out = "\
Last metadata expiration check: 0:12:01 ago on Mon 14 Dec 2026 09:00:00 AM UTC.

bash.x86_64                          5.2.26-3.fc40                  updates
kernel-core.x86_64                   6.11.4-201.fc40                updates
python3.12.x86_64                    3.12.7-1.fc40                  updates
glibc.i686                           2.39-22.fc40                   updates
glibc.x86_64                         2.39-22.fc40                   updates
texlive-collection-latexrecommended.noarch
                                     11:svn65512-71.fc40            updates
Obsoleting Packages
grub2-tools.x86_64                   1:2.06-121.fc40                updates
    grub2-tools.x86_64               1:2.06-116.fc40                @updates
";
        let pkgs = parse_check_update(out);
        let got: Vec<(&str, &str)> = pkgs
            .iter()
            .map(|p| (p.name.as_str(), p.version.as_str()))
            .collect();
        assert_eq!(
            got,
            vec![
                ("bash", "5.2.26-3.fc40"),
                ("kernel-core", "6.11.4-201.fc40"),
                ("python3.12", "3.12.7-1.fc40"),
                ("glibc", "2.39-22.fc40"),
                ("texlive-collection-latexrecommended", "11:svn65512-71.fc40"),
            ]
        );
        assert!(pkgs.iter().all(|p| p.installed));
    }

    #[test]
    fn parses_empty_check_update() {
        assert!(parse_check_update("").is_empty());
        assert!(parse_check_update("\nLast metadata expiration check: 0:00:01 ago.\n").is_empty());
    }

    #[test]
    fn parses_rpm_versions_keeping_newest() {
        let out = "\
bash 5.2.26-1.fc40
kernel-core 6.10.1-200.fc40
kernel-core 6.11.2-200.fc40
package nosuch is not installed
";
        let v = parse_rpm_versions(out);
        assert_eq!(v.get("bash").map(String::as_str), Some("5.2.26-1.fc40"));
        assert_eq!(v.get("kernel-core").map(String::as_str), Some("6.11.2-200.fc40"));
        assert!(!v.contains_key("package"));
        assert_eq!(v.len(), 2);
    }

    #[test]
    fn parses_multi_block_info() {
        let out = "\
Installed Packages
Name         : vim-enhanced
Version      : 9.1.719
Release      : 1.fc40
Summary      : A version of the VIM editor

Available Packages
Name         : vim-enhanced
Version      : 9.1.800
Release      : 1.fc40

Name         : neovim
Version      : 0.10.2
";
        let v = parse_info_versions(out);
        assert_eq!(v.get("vim-enhanced").map(String::as_str), Some("9.1.719"));
        assert_eq!(v.get("neovim").map(String::as_str), Some("0.10.2"));
    }
}
