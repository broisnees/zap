use std::process::{Command, Stdio};

use anyhow::{Context, Result};
use async_trait::async_trait;
use serde_json::Value;

use std::collections::HashSet;

use super::{
    bootstrap::{ensure_tool, BootstrapTarget},
    util, InstallResult, Package, PackageExtra, PackageManager,
};

/// Windows `winget` package manager backend
pub struct WingetBackend;

impl WingetBackend {
    pub fn new() -> Result<Self> {
        ensure_tool(BootstrapTarget::Winget)?;
        Ok(Self)
    }

    fn run_winget(args: &[&str]) -> Result<String> {
        let output = Command::new("winget")
            .args(args)
            .output()
            .with_context(|| format!("Failed to run winget {:?}", args))?;

        if !output.status.success() {
            anyhow::bail!("winget command failed (status: {:?})", output.status.code());
        }

        Ok(String::from_utf8_lossy(&output.stdout).to_string())
    }

    fn run_winget_json(args: &[&str]) -> Result<Value> {
        let mut extended_args = args.to_vec();
        extended_args.extend([
            "--accept-source-agreements",
            "--accept-package-agreements",
            "--output",
            "json",
        ]);
        let stdout = Self::run_winget(&extended_args)?;
        let value: Value =
            serde_json::from_str(&stdout).context("Failed to parse winget JSON output")?;
        Ok(value)
    }

    fn parse_packages(value: &Value) -> Vec<Package> {
        let mut packages = vec![];

        fn parse_entry(entry: &Value) -> Option<Package> {
            let id = entry
                .get("Id")
                .or_else(|| entry.get("id"))?
                .as_str()?
                .to_string();
            let version = entry
                .get("Version")
                .or_else(|| entry.get("version"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let display_name = entry
                .get("Name")
                .or_else(|| entry.get("name"))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let summary = entry
                .get("ShortDescription")
                .or_else(|| entry.get("Description"))
                .or_else(|| entry.get("summary"))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let publisher = entry
                .get("Publisher")
                .or_else(|| entry.get("publisher"))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());

            let description = match (display_name, summary.clone()) {
                (Some(name), Some(desc)) => Some(format!("{} - {}", name, desc)),
                (Some(name), None) => Some(name),
                (None, Some(desc)) => Some(desc),
                (None, None) => None,
            };

            // Upgrade listings carry the new version separately.
            let available = entry
                .get("AvailableVersion")
                .or_else(|| entry.get("Available"))
                .and_then(|v| v.as_str())
                .filter(|v| !v.is_empty())
                .map(|s| s.to_string());
            let (version, current_version) = match available {
                Some(new) => (new, Some(version).filter(|v| !v.is_empty())),
                None => (version, None),
            };

            let mut pkg = Package {
                name: id.clone(),
                version,
                description,
                popularity: 0.0,
                installed: false,
                maintainer: publisher,
                url: None,
                extra: PackageExtra {
                    current_version,
                    ..Default::default()
                },
            };

            if let Some(tags) = entry
                .get("Tags")
                .or_else(|| entry.get("tags"))
                .and_then(|v| v.as_array())
            {
                pkg.extra.keywords = tags
                    .iter()
                    .filter_map(|t| t.as_str().map(|s| s.to_string()))
                    .collect();
            }

            Some(pkg)
        }

        if let Some(arr) = value
            .get("Data")
            .or_else(|| value.get("data"))
            .and_then(|v| v.as_array())
        {
            for entry in arr {
                if let Some(pkg) = parse_entry(entry) {
                    packages.push(pkg);
                }
            }
        }

        if let Some(sources) = value
            .get("Sources")
            .or_else(|| value.get("sources"))
            .and_then(|v| v.as_array())
        {
            for source in sources {
                if let Some(pkgs) = source
                    .get("Packages")
                    .or_else(|| source.get("packages"))
                    .and_then(|v| v.as_array())
                {
                    for entry in pkgs {
                        if let Some(pkg) = parse_entry(entry) {
                            packages.push(pkg);
                        }
                    }
                }
            }
        }

        packages
    }
}

#[async_trait]
impl PackageManager for WingetBackend {
    fn name(&self) -> &str {
        "winget"
    }

    fn id(&self) -> &str {
        "winget"
    }

    async fn search(&self, query: &str) -> Result<Vec<Package>> {
        if query.len() < 2 {
            return Ok(vec![]);
        }

        let json = Self::run_winget_json(&["search", "--query", query])?;
        let mut packages = Self::parse_packages(&json);
        packages.truncate(40);

        // One `winget list` for the installed set (was one per result).
        if !packages.is_empty() {
            let installed: HashSet<String> = self
                .list_installed()
                .unwrap_or_default()
                .into_iter()
                .map(|(id, _)| id)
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
            let json = Self::run_winget_json(&["show", "--id", pkg, "--exact"])?;
            let mut parsed = Self::parse_packages(&json);
            if let Some(mut info) = parsed.pop() {
                info.installed = self.is_installed(&info.name)?;
                results.push(info);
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
            println!("--> Installing {} with winget...", pkg.name);
            let status = Command::new("winget")
                .args([
                    "install",
                    "--id",
                    &pkg.name,
                    "--exact",
                    "--accept-package-agreements",
                    "--accept-source-agreements",
                ])
                .stdin(Stdio::inherit())
                .stdout(Stdio::inherit())
                .stderr(Stdio::inherit())
                .status()
                .context("Failed to run winget install")?;

            let success = status.success();
            results.push(InstallResult {
                package: pkg.name.clone(),
                success,
                message: if success {
                    None
                } else {
                    Some("winget install failed".to_string())
                },
            });
        }

        Ok(results)
    }

    fn is_installed(&self, package: &str) -> Result<bool> {
        let json = Self::run_winget_json(&["list", "--id", package, "--exact"])?;
        let packages = Self::parse_packages(&json);
        Ok(!packages.is_empty())
    }

    fn list_installed(&self) -> Result<Vec<(String, String)>> {
        let json = Self::run_winget_json(&["list"])?;
        let packages = Self::parse_packages(&json);
        Ok(packages
            .into_iter()
            .map(|pkg| (pkg.name, pkg.version))
            .collect())
    }

    async fn check_updates(&self) -> Result<Vec<Package>> {
        let mut updates = match Self::run_winget_json(&["upgrade"]) {
            Ok(json) => Self::parse_packages(&json),
            // Released winget has no JSON output for `upgrade`: read the table.
            Err(_) => {
                let stdout = Self::run_winget(&["upgrade", "--accept-source-agreements"])?;
                parse_upgrade_table(&stdout)
            }
        };
        for pkg in &mut updates {
            pkg.installed = true;
        }
        Ok(updates)
    }

    async fn update(&self, packages: &[Package]) -> Result<Vec<InstallResult>> {
        const AGREE: [&str; 2] = ["--accept-package-agreements", "--accept-source-agreements"];

        if packages.is_empty() {
            println!("--> Upgrading all winget packages...");
            let mut args = vec!["upgrade", "--all"];
            args.extend(AGREE);
            let status = util::run_inherit("winget", &args).context("Failed to run winget upgrade")?;
            return Ok(util::batch_results(&["all"], &status, "winget upgrade"));
        }

        let mut results = vec![];
        for pkg in packages {
            println!("--> Upgrading {} with winget...", pkg.name);
            let mut args = vec!["upgrade", "--id", pkg.name.as_str(), "--exact"];
            args.extend(AGREE);
            let status = util::run_inherit("winget", &args).context("Failed to run winget upgrade")?;
            results.extend(util::batch_results(&[&pkg.name], &status, "winget upgrade"));
        }
        Ok(results)
    }

    async fn remove(&self, packages: &[String]) -> Result<Vec<InstallResult>> {
        let mut results = vec![];
        for id in packages {
            let status = util::run_inherit(
                "winget",
                &["uninstall", "--id", id, "-e", "--accept-source-agreements"],
            )
            .context("Failed to run winget uninstall")?;
            results.extend(util::batch_results(&[id], &status, "winget uninstall"));
        }
        Ok(results)
    }
}

/// Split the first fixed-width table in `stdout` (a header row followed by a
/// `----` rule) into rows of trimmed cells. Column bounds come from the dash
/// runs in the rule when it has gaps (scoop), otherwise from the header
/// words (winget draws one unbroken rule). Rows end at the first blank line.
pub(super) fn parse_table(stdout: &str) -> Vec<Vec<String>> {
    // Progress spinners are redrawn with `\r`; keep what was drawn last.
    let lines: Vec<&str> = stdout
        .lines()
        .map(|l| l.rsplit('\r').next().unwrap_or(l))
        .collect();
    let is_rule = |l: &str| {
        let t = l.trim();
        t.len() >= 3 && t.chars().all(|c| c == '-' || c == ' ')
    };
    let Some(rule_idx) = lines.iter().position(|l| is_rule(l)) else {
        return vec![];
    };
    if rule_idx == 0 {
        return vec![];
    }

    let starts_of = |line: &str, mark: fn(char) -> bool| -> Vec<usize> {
        let mut starts = vec![];
        let mut prev_mark = false;
        for (i, c) in line.chars().enumerate() {
            let m = mark(c);
            if m && !prev_mark {
                starts.push(i);
            }
            prev_mark = m;
        }
        starts
    };
    let rule = lines[rule_idx];
    let mut starts = starts_of(rule, |c| c == '-');
    if starts.len() < 2 {
        starts = starts_of(lines[rule_idx - 1], |c| !c.is_whitespace());
    }

    let mut rows = vec![];
    for line in &lines[rule_idx + 1..] {
        if line.trim().is_empty() {
            break;
        }
        let chars: Vec<char> = line.chars().collect();
        let cells = starts
            .iter()
            .enumerate()
            .map(|(k, &start)| {
                let end = starts.get(k + 1).copied().unwrap_or(chars.len()).min(chars.len());
                let start = start.min(end);
                chars[start..end].iter().collect::<String>().trim().to_string()
            })
            .collect();
        rows.push(cells);
    }
    rows
}

/// Parse the `winget upgrade` table: `Name  Id  Version  Available  Source`.
fn parse_upgrade_table(stdout: &str) -> Vec<Package> {
    parse_table(stdout)
        .into_iter()
        .filter_map(|cells| {
            let [name, id, version, available, ..] = cells.as_slice() else {
                return None;
            };
            // Footer lines ("3 upgrades available.") fill only the first cell.
            if id.is_empty() || available.is_empty() {
                return None;
            }
            let mut pkg = Package::new(id.as_str(), available.as_str());
            pkg.description = Some(name.clone()).filter(|n| !n.is_empty());
            pkg.installed = true;
            pkg.extra.current_version = Some(version.clone()).filter(|v| !v.is_empty());
            Some(pkg)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_upgrade_table() {
        let out = "\
   - \r   \\ \r\
Name                         Id                        Version      Available    Source
---------------------------------------------------------------------------------------
Git                          Git.Git                   2.46.0       2.47.1       winget
Microsoft Edge               Microsoft.Edge            131.0.2903.8 131.0.2903.99 winget
PowerShell 7.4.5.0-x64       Microsoft.PowerShell      7.4.5.0      7.4.6.0      winget
3 upgrades available.
";
        let pkgs = parse_upgrade_table(out);
        let got: Vec<(&str, &str, Option<&str>)> = pkgs
            .iter()
            .map(|p| (p.name.as_str(), p.version.as_str(), p.extra.current_version.as_deref()))
            .collect();
        assert_eq!(
            got,
            vec![
                ("Git.Git", "2.47.1", Some("2.46.0")),
                ("Microsoft.Edge", "131.0.2903.99", Some("131.0.2903.8")),
                ("Microsoft.PowerShell", "7.4.6.0", Some("7.4.5.0")),
            ]
        );
        assert!(parse_upgrade_table("No installed package found matching input criteria.\n").is_empty());
    }

    #[test]
    fn parses_json_upgrade_entries() {
        let json: Value = serde_json::from_str(
            r#"{"Data":[{"Id":"Git.Git","Name":"Git","Version":"2.46.0","AvailableVersion":"2.47.1"}]}"#,
        )
        .unwrap();
        let pkgs = WingetBackend::parse_packages(&json);
        assert_eq!(pkgs[0].version, "2.47.1");
        assert_eq!(pkgs[0].extra.current_version.as_deref(), Some("2.46.0"));
    }
}
