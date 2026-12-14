use anyhow::{Context, Result};
use async_trait::async_trait;
use serde::Deserialize;
use colored::Colorize;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use super::sudo;
use super::util::{batch_results, is_newer};
use super::{InstallResult, Package, PackageExtra, PackageManager};

const AUR_RPC_URL: &str = "https://aur.archlinux.org/rpc/v5";
const MAX_RESULTS: usize = 30;

#[derive(Debug, Deserialize)]
struct AurApiPackage {
    #[serde(rename = "ID")]
    id: u64,
    #[serde(rename = "Name")]
    name: String,
    #[serde(rename = "Description")]
    description: Option<String>,
    #[serde(rename = "Version")]
    version: String,
    #[serde(rename = "NumVotes")]
    num_votes: u32,
    #[serde(rename = "Popularity")]
    popularity: f64,
    #[serde(rename = "Maintainer")]
    maintainer: Option<String>,
    #[serde(rename = "URL")]
    url: Option<String>,
    #[serde(rename = "URLPath")]
    url_path: Option<String>,
    #[serde(rename = "OutOfDate")]
    out_of_date: Option<u64>,
    #[serde(rename = "Depends", default)]
    depends: Vec<String>,
    #[serde(rename = "License", default)]
    license: Vec<String>,
}

impl From<AurApiPackage> for Package {
    fn from(aur: AurApiPackage) -> Self {
        Package {
            name: aur.name,
            version: aur.version,
            description: aur.description,
            popularity: aur.popularity,
            installed: false,
            maintainer: aur.maintainer,
            url: aur.url,
            extra: PackageExtra {
                aur_id: Some(aur.id),
                aur_votes: Some(aur.num_votes),
                aur_url_path: aur.url_path,
                out_of_date: aur.out_of_date,
                depends: aur.depends,
                license: aur.license,
                ..Default::default()
            },
        }
    }
}

#[derive(Debug, Deserialize)]
struct AurResponse {
    #[serde(rename = "type")]
    #[allow(dead_code)]
    response_type: String,
    #[allow(dead_code)]
    resultcount: u32,
    results: Vec<AurApiPackage>,
    #[serde(default)]
    error: Option<String>,
}

/// AUR (Arch User Repository) package manager backend
pub struct AurBackend {
    client: reqwest::Client,
    build_dir: PathBuf,
}

impl AurBackend {
    pub fn new() -> Result<Self> {
        let client = reqwest::Client::builder()
            .user_agent(concat!("zap/", env!("CARGO_PKG_VERSION")))
            .gzip(true)
            .connect_timeout(std::time::Duration::from_secs(10))
            .timeout(std::time::Duration::from_secs(60))
            .build()
            .context("Failed to create HTTP client")?;

        let build_dir = get_build_dir()?;
        std::fs::create_dir_all(&build_dir)?;

        Ok(Self { client, build_dir })
    }

    /// Download PKGBUILD snapshot for a package
    pub async fn download_snapshot(&self, package: &Package) -> Result<Vec<u8>> {
        let url_path = package
            .extra
            .aur_url_path
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("Package {} has no AUR URL path", package.name))?;

        let url = format!("https://aur.archlinux.org{}", url_path);

        let resp = self
            .client
            .get(&url)
            .send()
            .await
            .context("Failed to download snapshot")?;
        if !resp.status().is_success() {
            anyhow::bail!("AUR returned {} for {}", resp.status(), package.name);
        }
        let bytes = resp.bytes().await.context("Failed to read snapshot bytes")?;
        Ok(bytes.to_vec())
    }

    /// Directory a package's snapshot unpacks into. Snapshots are named after
    /// the pkg*base*, which differs from the package name for split packages.
    fn pkg_dir(&self, package: &Package) -> PathBuf {
        let base = package
            .extra
            .aur_url_path
            .as_deref()
            .and_then(|p| p.rsplit('/').next())
            .and_then(|f| f.strip_suffix(".tar.gz"))
            .unwrap_or(&package.name);
        self.build_dir.join(base)
    }

    fn extract_snapshot(&self, package: &Package, data: &[u8]) -> Result<PathBuf> {
        let pkg_dir = self.pkg_dir(package);

        if pkg_dir.exists() {
            std::fs::remove_dir_all(&pkg_dir)?;
        }

        let tar_gz = flate2::read::GzDecoder::new(data);
        let mut archive = tar::Archive::new(tar_gz);
        archive.unpack(&self.build_dir)?;

        if !pkg_dir.join("PKGBUILD").exists() {
            anyhow::bail!("snapshot for {} has no PKGBUILD", package.name);
        }
        Ok(pkg_dir)
    }

    /// Download and unpack many snapshots at once (bounded parallelism).
    /// Returns the packages that are ready to build.
    async fn fetch_snapshots(&self, packages: &[Package]) -> Vec<(Package, Result<PathBuf>)> {
        use futures::StreamExt;
        if packages.is_empty() {
            return Vec::new();
        }
        if packages.len() > 1 {
            println!(
                "{} downloading {} PKGBUILDs in parallel…",
                "↓".cyan(),
                packages.len()
            );
        }
        futures::stream::iter(packages.iter().cloned())
            .map(|pkg| async move {
                let res = match self.download_snapshot(&pkg).await {
                    Ok(bytes) => self.extract_snapshot(&pkg, &bytes),
                    Err(e) => Err(e),
                };
                (pkg, res)
            })
            .buffered(crate::download::concurrency())
            .collect()
            .await
    }

    /// Parse PKGBUILD to extract all dependencies
    fn parse_pkgbuild_dependencies(&self, pkg_dir: &PathBuf) -> Result<Vec<String>> {
        let pkgbuild = pkg_dir.join("PKGBUILD");
        if !pkgbuild.exists() {
            return Ok(vec![]);
        }

        let content = std::fs::read_to_string(&pkgbuild).context("Failed to read PKGBUILD")?;

        let mut deps = Vec::new();
        let mut in_array = false;
        let mut current_deps = Vec::new();

        for line in content.lines() {
            let line = line.trim();

            // Skip comments and empty lines
            if line.is_empty() || line.starts_with('#') {
                continue;
            }

            // Check for dependency arrays: depends, makedepends, checkdepends
            if line.starts_with("depends=")
                || line.starts_with("makedepends=")
                || line.starts_with("checkdepends=")
            {
                // Check if it's an array assignment (bash array syntax)
                if line.contains("(") {
                    in_array = true;
                    current_deps.clear();

                    // Extract dependencies from the line
                    if let Some(start) = line.find('(') {
                        let rest = &line[start + 1..];

                        // Check if array closes on same line
                        if let Some(end) = rest.rfind(')') {
                            let deps_str = &rest[..end];
                            // Parse quoted strings
                            let mut current = String::new();
                            let mut in_quotes = false;
                            let mut quote_char = '\0';

                            for ch in deps_str.chars() {
                                match ch {
                                    '\'' | '"' if !in_quotes => {
                                        in_quotes = true;
                                        quote_char = ch;
                                    }
                                    '\'' | '"' if in_quotes && ch == quote_char => {
                                        in_quotes = false;
                                        quote_char = '\0';
                                        if !current.is_empty() {
                                            current_deps.push(current.clone());
                                            current.clear();
                                        }
                                    }
                                    _ if in_quotes => {
                                        current.push(ch);
                                    }
                                    _ if ch.is_whitespace() && !in_quotes => {
                                        if !current.is_empty() {
                                            current_deps.push(current.clone());
                                            current.clear();
                                        }
                                    }
                                    _ if !in_quotes => {
                                        current.push(ch);
                                    }
                                    _ => {}
                                }
                            }

                            if !current.is_empty() {
                                current_deps.push(current);
                            }

                            in_array = false;
                            deps.append(&mut current_deps);
                        } else {
                            // Multi-line array, continue reading
                            let deps_str = rest;
                            let mut current = String::new();
                            let mut in_quotes = false;
                            let mut quote_char = '\0';

                            for ch in deps_str.chars() {
                                match ch {
                                    '\'' | '"' if !in_quotes => {
                                        in_quotes = true;
                                        quote_char = ch;
                                    }
                                    '\'' | '"' if in_quotes && ch == quote_char => {
                                        in_quotes = false;
                                        quote_char = '\0';
                                        if !current.is_empty() {
                                            current_deps.push(current.clone());
                                            current.clear();
                                        }
                                    }
                                    _ if in_quotes => {
                                        current.push(ch);
                                    }
                                    _ if ch.is_whitespace() && !in_quotes => {
                                        if !current.is_empty() {
                                            current_deps.push(current.clone());
                                            current.clear();
                                        }
                                    }
                                    _ if !in_quotes => {
                                        current.push(ch);
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                } else {
                    // Single dependency (not an array)
                    if let Some(dep) = line.split('=').nth(1) {
                        let dep = dep.trim().trim_matches('"').trim_matches('\'');
                        if !dep.is_empty() {
                            deps.push(dep.to_string());
                        }
                    }
                }
            } else if in_array {
                // Continue reading multi-line array
                let line = line.trim();
                if line == ")" {
                    in_array = false;
                    deps.append(&mut current_deps);
                } else {
                    // Parse quoted strings from this line
                    let mut current = String::new();
                    let mut in_quotes = false;
                    let mut quote_char = '\0';

                    for ch in line.chars() {
                        match ch {
                            '\'' | '"' if !in_quotes => {
                                in_quotes = true;
                                quote_char = ch;
                            }
                            '\'' | '"' if in_quotes && ch == quote_char => {
                                in_quotes = false;
                                quote_char = '\0';
                                if !current.is_empty() {
                                    current_deps.push(current.clone());
                                    current.clear();
                                }
                            }
                            _ if in_quotes => {
                                current.push(ch);
                            }
                            _ if ch.is_whitespace() && !in_quotes => {
                                if !current.is_empty() {
                                    current_deps.push(current.clone());
                                    current.clear();
                                }
                            }
                            _ if !in_quotes && ch != '(' && ch != ')' => {
                                current.push(ch);
                            }
                            _ => {}
                        }
                    }

                    if !current.is_empty() && in_quotes {
                        // Unclosed quote, might continue on next line
                    } else if !current.is_empty() {
                        current_deps.push(current);
                    }
                }
            }
        }

        // Clean up dependencies (remove version constraints, etc.)
        let cleaned_deps: Vec<String> = deps
            .iter()
            .map(|dep| {
                // Remove version constraints like >=, =, etc.
                // Also handle package names with operators: package>=1.0 -> package
                dep.split_whitespace()
                    .next()
                    .unwrap_or(dep)
                    .split(['>', '<', '='])
                    .next()
                    .unwrap_or(dep)
                    .to_string()
            })
            .filter(|dep| !dep.is_empty() && dep != "(" && dep != ")")
            .collect();

        Ok(cleaned_deps)
    }


    /// Names from `deps` that no installed package satisfies (one `pacman -T`).
    fn unsatisfied(deps: &[String]) -> Vec<String> {
        if deps.is_empty() {
            return Vec::new();
        }
        match Command::new("pacman").arg("-T").args(deps).output() {
            Ok(o) => String::from_utf8_lossy(&o.stdout)
                .lines()
                .map(|l| l.trim().to_string())
                .filter(|l| !l.is_empty())
                .collect(),
            Err(_) => deps.to_vec(),
        }
    }

    /// Of `names`, the ones the sync repos provide (one `pacman -Si`).
    /// makepkg -s installs those itself, so we only resolve the rest via AUR.
    fn in_repos(names: &[String]) -> HashSet<String> {
        if names.is_empty() {
            return HashSet::new();
        }
        let Ok(o) = Command::new("pacman")
            .arg("-Si")
            .args(names)
            .env("LC_ALL", "C")
            .stderr(Stdio::null())
            .output()
        else {
            return HashSet::new();
        };
        let mut found: HashSet<String> = String::from_utf8_lossy(&o.stdout)
            .lines()
            .filter_map(|l| l.strip_prefix("Name"))
            .filter_map(|l| l.split_once(':').map(|(_, v)| v.trim().to_string()))
            .collect();
        // Virtual names (e.g. "sh", "java-runtime") are satisfiable from the
        // repos even though no package has that exact name.
        for name in names {
            if !found.contains(name)
                && Command::new("pacman")
                    .args(["-Sp", "--print-format", "%n", name])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .map(|s| s.success())
                    .unwrap_or(false)
            {
                found.insert(name.clone());
            }
        }
        found
    }

    /// Resolve the AUR packages `package` needs, level by level: each level's
    /// PKGBUILDs download in parallel and each level costs one `pacman -T`,
    /// one `pacman -Si` and one batched AUR RPC call — not a process and two
    /// HTTP requests per dependency. Returns dependencies in build order (a
    /// topological order: every package comes after the AUR packages it
    /// needs); every returned package's snapshot is already unpacked.
    async fn resolve_aur_dependencies(&self, package: &Package) -> Result<Vec<Package>> {
        let mut visited: HashSet<String> = HashSet::from([package.name.clone()]);
        let mut edges: HashMap<String, Vec<String>> = HashMap::new();
        let mut found: HashMap<String, Package> = HashMap::new();
        let mut frontier = vec![package.clone()];

        let mut first = true;
        while !frontier.is_empty() {
            let mut dep_names: Vec<String> = Vec::new();
            let mut fetched_any = false;
            for (pkg, res) in self.fetch_snapshots(&frontier).await {
                match res.and_then(|dir| self.parse_pkgbuild_dependencies(&dir)) {
                    Ok(deps) => {
                        dep_names.extend(deps.iter().cloned());
                        edges.insert(pkg.name.clone(), deps);
                        if !first {
                            found.insert(pkg.name.clone(), pkg);
                        }
                        fetched_any = true;
                    }
                    Err(e) => eprintln!("  {} {}: {e}", "!".yellow(), pkg.name),
                }
            }
            if first && !fetched_any {
                anyhow::bail!("Could not download the PKGBUILD for {}", package.name);
            }
            first = false;

            dep_names.sort();
            dep_names.dedup();
            dep_names.retain(|d| !visited.contains(d));
            visited.extend(dep_names.iter().cloned());
            let missing = Self::unsatisfied(&dep_names);
            let repo = Self::in_repos(&missing);
            let aur_names: Vec<&str> = missing
                .iter()
                .filter(|d| !repo.contains(*d))
                .map(String::as_str)
                .collect();

            frontier = if aur_names.is_empty() {
                Vec::new()
            } else {
                self.info(&aur_names).await.unwrap_or_default()
            };
        }

        Ok(topo_order(&package.name, &edges, found))
    }

    /// Build and install one package from its already-unpacked snapshot.
    /// `makepkg -s` pulls repo dependencies; PGP/checksum verification stays on.
    fn build_package(&self, package: &Package, as_dep: bool) -> Result<()> {
        let pkg_dir = self.pkg_dir(package);
        if !pkg_dir.join("PKGBUILD").exists() {
            anyhow::bail!("PKGBUILD for {} is missing", package.name);
        }
        println!("{} building {}…", "→".magenta().bold(), package.name.cyan().bold());

        let mut cmd = Command::new("makepkg");
        cmd.current_dir(&pkg_dir).args(["-s", "-f", "--noconfirm"]);
        let status = cmd
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .status()
            .context("Failed to run makepkg")?;
        if !status.success() {
            anyhow::bail!("makepkg failed for {}", package.name);
        }

        let built = built_packages(&pkg_dir, package)?;
        let mut args = vec!["pacman", "-U", "--noconfirm"];
        if as_dep {
            args.push("--asdeps");
        }
        let paths: Vec<String> = built.iter().map(|p| p.to_string_lossy().into_owned()).collect();
        args.extend(paths.iter().map(String::as_str));
        let status = sudo::run_sudo(&args).context("Failed to run pacman -U")?;
        if !status.success() {
            anyhow::bail!("pacman -U failed for {}", package.name);
        }
        Ok(())
    }

    /// Install `package` and the AUR packages it depends on. With `force`,
    /// rebuild even if some version is installed (that's an upgrade).
    async fn install_with_deps(&self, package: &Package, force: bool) -> Result<()> {
        if !force && self.is_installed(&package.name)? {
            println!("  {} {} is already installed", "✓".green(), package.name);
            return Ok(());
        }

        println!("{} resolving dependencies for {}…", "→".magenta().bold(), package.name);
        let deps = self.resolve_aur_dependencies(package).await?;
        let pending: Vec<&Package> = deps
            .iter()
            .filter(|d| !self.is_installed(&d.name).unwrap_or(false))
            .collect();
        if !pending.is_empty() {
            println!(
                "{} {} AUR {}: {}",
                "→".magenta().bold(),
                pending.len(),
                if pending.len() == 1 { "dependency" } else { "dependencies" },
                pending.iter().map(|p| p.name.as_str()).collect::<Vec<_>>().join(", ")
            );
        }
        for dep in pending {
            self.build_package(dep, true)
                .with_context(|| format!("dependency {} of {}", dep.name, package.name))?;
        }
        self.build_package(package, false)
    }

    /// Foreign (AUR) packages whose AUR version is newer than the installed one.
    async fn aur_updates(&self) -> Result<Vec<Package>> {
        let installed = self.list_installed()?;
        if installed.is_empty() {
            return Ok(vec![]);
        }
        let names: Vec<&str> = installed.iter().map(|(n, _)| n.as_str()).collect();
        let mut updates = Vec::new();
        // The RPC accepts many names per call; stay well under URL limits.
        for chunk in names.chunks(150) {
            for mut pkg in self.info(chunk).await? {
                if let Some((_, have)) = installed.iter().find(|(n, _)| *n == pkg.name) {
                    if vercmp_newer(&pkg.version, have) {
                        pkg.installed = true;
                        pkg.extra.current_version = Some(have.clone());
                        updates.push(pkg);
                    }
                }
            }
        }
        Ok(updates)
    }
}

/// Post-order DFS from `root` over the AUR dependency graph: each package is
/// emitted after everything it depends on. Names with no entry in `found`
/// (repo packages, the root itself) are walked but not emitted; cycles are
/// broken at the back edge, as makepkg would fail on them anyway.
fn topo_order(
    root: &str,
    edges: &HashMap<String, Vec<String>>,
    mut found: HashMap<String, Package>,
) -> Vec<Package> {
    fn visit(
        name: &str,
        edges: &HashMap<String, Vec<String>>,
        seen: &mut HashSet<String>,
        out: &mut Vec<String>,
    ) {
        if !seen.insert(name.to_string()) {
            return;
        }
        for dep in edges.get(name).into_iter().flatten() {
            visit(dep, edges, seen, out);
        }
        out.push(name.to_string());
    }
    let mut names = Vec::new();
    visit(root, edges, &mut HashSet::new(), &mut names);
    names.into_iter().filter_map(|n| found.remove(&n)).collect()
}

/// The package file makepkg just built for `package`. `makepkg --packagelist`
/// prints the exact paths for the current PKGBUILD version, honouring
/// PKGDEST and PKGEXT from makepkg.conf, so stale builds and sibling split
/// packages (`foo` vs `foo-git`) can't be picked by mistake.
fn built_packages(dir: &Path, package: &Package) -> Result<Vec<PathBuf>> {
    let out = Command::new("makepkg")
        .current_dir(dir)
        .arg("--packagelist")
        .stderr(Stdio::null())
        .output()
        .context("Failed to run makepkg --packagelist")?;
    let listed = String::from_utf8_lossy(&out.stdout);
    let wanted = select_built(&listed, &package.name);
    let files: Vec<PathBuf> = wanted.into_iter().map(PathBuf::from).filter(|p| p.exists()).collect();
    if files.is_empty() {
        anyhow::bail!("makepkg produced no package for {}", package.name);
    }
    Ok(files)
}

/// From `makepkg --packagelist` output, the file(s) whose pkgname is exactly
/// `name`. File names are `pkgname-pkgver-pkgrel-arch.pkg.tar.*`; pkgver,
/// pkgrel and arch contain no dashes, so pkgname is everything before the
/// last three dash-separated fields.
fn select_built<'a>(listed: &'a str, name: &str) -> Vec<&'a str> {
    listed
        .lines()
        .map(str::trim)
        .filter(|line| {
            let file = line.rsplit('/').next().unwrap_or(line);
            let Some(stem) = file.split(".pkg.tar").next() else { return false };
            let mut parts = stem.rsplitn(4, '-');
            let (_arch, _rel, _ver) = (parts.next(), parts.next(), parts.next());
            parts.next() == Some(name)
        })
        .collect()
}

/// pacman's own `vercmp` when available, else a close approximation.
fn vercmp_newer(candidate: &str, installed: &str) -> bool {
    if let Ok(o) = Command::new("vercmp").args([candidate, installed]).output() {
        if let Ok(n) = String::from_utf8_lossy(&o.stdout).trim().parse::<i32>() {
            return n > 0;
        }
    }
    is_newer(candidate, installed)
}

#[async_trait]
impl PackageManager for AurBackend {
    fn name(&self) -> &str {
        "AUR (Arch User Repository)"
    }

    fn id(&self) -> &str {
        "aur"
    }

    fn needs_root(&self) -> bool {
        true
    }

    async fn search(&self, query: &str) -> Result<Vec<Package>> {
        if query.len() < 2 {
            return Ok(vec![]);
        }

        for by in ["name", "name-desc"] {
            let url = format!("{}/search/{}?by={by}", AUR_RPC_URL, urlencoded(query));
            let response: AurResponse = self
                .client
                .get(&url)
                .send()
                .await
                .context("Failed to send search request")?
                .json()
                .await
                .context("Failed to parse search response")?;

            if let Some(error) = &response.error {
                if error.contains("Too many") {
                    return Ok(vec![]);
                }
                if by == "name-desc" {
                    anyhow::bail!("AUR API error: {}", error);
                }
                continue;
            }
            if response.results.is_empty() && by == "name" {
                continue;
            }

            let mut results: Vec<Package> =
                response.results.into_iter().map(Package::from).collect();
            results.sort_by(|a, b| {
                b.popularity
                    .partial_cmp(&a.popularity)
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
            results.truncate(MAX_RESULTS);
            return Ok(results);
        }
        Ok(vec![])
    }

    async fn info(&self, packages: &[&str]) -> Result<Vec<Package>> {
        if packages.is_empty() {
            return Ok(vec![]);
        }

        let args: String = packages
            .iter()
            .map(|p| format!("arg[]={}", urlencoded(p)))
            .collect::<Vec<_>>()
            .join("&");

        let url = format!("{}/info?{}", AUR_RPC_URL, args);

        let response: AurResponse = self
            .client
            .get(&url)
            .send()
            .await
            .context("Failed to send info request")?
            .json()
            .await
            .context("Failed to parse info response")?;

        if let Some(error) = response.error {
            anyhow::bail!("AUR API error: {}", error);
        }

        // Records without a URL path aren't installable from the AUR.
        Ok(response
            .results
            .into_iter()
            .map(Package::from)
            .filter(|pkg| pkg.extra.aur_url_path.is_some())
            .collect())
    }

    async fn install(&self, packages: &[Package]) -> Result<Vec<InstallResult>> {
        let mut results = vec![];

        for package in packages {
            if package.extra.aur_url_path.is_none() {
                results.push(InstallResult {
                    package: package.name.clone(),
                    success: false,
                    message: Some(format!(
                        "{} is not an AUR package (try: zap pacman install {})",
                        package.name, package.name
                    )),
                });
                continue;
            }

            let result = self.install_with_deps(package, false).await;
            results.push(InstallResult {
                package: package.name.clone(),
                success: result.is_ok(),
                message: result.err().map(|e| format!("{e:#}")),
            });
        }

        Ok(results)
    }

    /// Full system upgrade: repo packages via `pacman -Syu` (never a partial
    /// upgrade), then rebuild the outdated AUR packages.
    async fn update(&self, packages: &[Package]) -> Result<Vec<InstallResult>> {
        let mut results = Vec::new();
        let repo_requested =
            packages.is_empty() || packages.iter().any(|p| p.extra.aur_url_path.is_none());

        if repo_requested {
            println!("{} upgrading repo packages (pacman -Syu)…", "→".magenta().bold());
            let status = sudo::run_sudo(&["pacman", "-Syu", "--noconfirm"])
                .context("Failed to run pacman -Syu")?;
            let repo: Vec<&str> = packages
                .iter()
                .filter(|p| p.extra.aur_url_path.is_none())
                .map(|p| p.name.as_str())
                .collect();
            results.extend(batch_results(
                if repo.is_empty() { &["repo packages"][..] } else { &repo[..] },
                &status,
                "pacman -Syu",
            ));
            if !status.success() {
                return Ok(results);
            }
        }

        let aur: Vec<Package> = if packages.is_empty() {
            self.aur_updates().await?
        } else {
            packages.iter().filter(|p| p.extra.aur_url_path.is_some()).cloned().collect()
        };
        for pkg in &aur {
            let res = self.install_with_deps(pkg, true).await;
            results.push(InstallResult {
                package: pkg.name.clone(),
                success: res.is_ok(),
                message: res.err().map(|e| format!("{e:#}")),
            });
        }
        Ok(results)
    }

    async fn remove(&self, packages: &[String]) -> Result<Vec<InstallResult>> {
        // zap already asked; don't let pacman ask again.
        let mut args = vec!["pacman", "-Rns", "--noconfirm"];
        args.extend(packages.iter().map(String::as_str));
        let status = sudo::run_sudo(&args).context("Failed to run pacman -Rns")?;
        Ok(batch_results(packages, &status, "pacman -Rns"))
    }

    fn is_installed(&self, package: &str) -> Result<bool> {
        let output = Command::new("pacman")
            .args(["-Q", package])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?;

        Ok(output.success())
    }

    fn list_installed(&self) -> Result<Vec<(String, String)>> {
        let output = Command::new("pacman")
            .args(["-Qm"]) // Foreign packages (AUR)
            .output()?;

        if !output.status.success() {
            return Ok(vec![]);
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        Ok(stdout
            .lines()
            .filter_map(|line| {
                let mut parts = line.split_whitespace();
                Some((parts.next()?.to_string(), parts.next()?.to_string()))
            })
            .collect())
    }

    /// Repo and AUR updates together, so `zap update` on Arch covers the
    /// whole system. Repo entries have no `aur_url_path`.
    async fn check_updates(&self) -> Result<Vec<Package>> {
        let repo = tokio::task::block_in_place(super::pacman::repo_updates);
        let mut all = repo;
        all.extend(self.aur_updates().await?);
        Ok(all)
    }
}

fn get_build_dir() -> Result<PathBuf> {
    let dirs = directories::ProjectDirs::from("com", "zap", "zap")
        .ok_or_else(|| anyhow::anyhow!("Could not determine build directory"))?;
    Ok(dirs.cache_dir().join("builds"))
}

fn urlencoded(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selects_exact_split_package() {
        let listed = "/home/u/pkgs/foo-1.0-1-x86_64.pkg.tar.zst\n\
/home/u/pkgs/foo-git-1.0-1-x86_64.pkg.tar.zst\n\
/home/u/pkgs/foo-debug-1.0-1-x86_64.pkg.tar.zst\n";
        assert_eq!(select_built(listed, "foo"), vec!["/home/u/pkgs/foo-1.0-1-x86_64.pkg.tar.zst"]);
        assert_eq!(select_built(listed, "foo-git"), vec!["/home/u/pkgs/foo-git-1.0-1-x86_64.pkg.tar.zst"]);
        assert!(select_built(listed, "bar").is_empty());
    }

    #[test]
    fn orders_dependencies_before_dependents() {
        // root -> a, b; a -> b; b -> c (repo pkg, not in found)
        let edges: HashMap<String, Vec<String>> = [
            ("root", vec!["a", "b"]),
            ("a", vec!["b"]),
            ("b", vec!["c"]),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.into_iter().map(String::from).collect()))
        .collect();
        let found: HashMap<String, Package> =
            ["a", "b"].into_iter().map(|n| (n.to_string(), Package::new(n, "1"))).collect();
        let order: Vec<String> = topo_order("root", &edges, found).into_iter().map(|p| p.name).collect();
        assert_eq!(order, vec!["b", "a"]);
    }

    #[test]
    fn encodes_utf8_bytes() {
        assert_eq!(urlencoded("a b"), "a+b");
        assert_eq!(urlencoded("é"), "%C3%A9");
    }
}
