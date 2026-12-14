use std::collections::HashSet;
use std::process::{Command, Stdio};

use anyhow::{Context, Result};
use async_trait::async_trait;

use super::{
    bootstrap::{ensure_tool, BootstrapTarget},
    util, InstallResult, Package, PackageExtra, PackageManager,
};

/// Flags every read-only query passes: never stop at the source-agreement
/// prompt, never wait for input.
const QUERY_FLAGS: [&str; 2] = ["--accept-source-agreements", "--disable-interactivity"];

/// Rows kept from `winget search`.
const SEARCH_LIMIT: usize = 40;

/// Windows `winget` package manager backend.
///
/// Released winget has no machine-readable output (`--output json` never
/// shipped), so every query parses winget's text: fixed-width tables for
/// search/list/upgrade and `Key: value` lines for `show`. Packages are always
/// named by their winget **Id** (what `--id <Id> -e` needs); the human name
/// goes into `description`.
pub struct WingetBackend;

impl WingetBackend {
    pub fn new() -> Result<Self> {
        ensure_tool(BootstrapTarget::Winget)?;
        Ok(Self)
    }

    fn query_args<'a>(args: &[&'a str]) -> Vec<&'a str> {
        let mut all = args.to_vec();
        all.extend(QUERY_FLAGS);
        all
    }

    /// Run a read-only winget query and return stdout.
    ///
    /// The exit status is not checked: "nothing found" is an error code for
    /// winget (`list --id X` of a missing package, a search without hits),
    /// and the parsers already return nothing when there is no table.
    fn run_query(args: &[&str]) -> Result<String> {
        let output = Command::new("winget")
            .args(Self::query_args(args))
            .stdin(Stdio::null())
            .output()
            .with_context(|| format!("Failed to run winget {}", args.join(" ")))?;
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    /// [`Self::run_query`] without blocking the runtime, so two queries can
    /// run side by side.
    async fn run_query_async(args: &[&str]) -> Result<String> {
        let output = tokio::process::Command::new("winget")
            .args(Self::query_args(args))
            .stdin(Stdio::null())
            .output()
            .await
            .with_context(|| format!("Failed to run winget {}", args.join(" ")))?;
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    /// Ids of every installed package, lowercased (winget ids are
    /// case-insensitive).
    fn installed_ids(list_stdout: &str) -> HashSet<String> {
        parse_list_table(list_stdout)
            .into_iter()
            .map(|(id, _)| id.to_lowercase())
            .collect()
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

        // The search and the installed list (for the "installed" marks) are
        // independent: run both winget processes at once.
        let count = SEARCH_LIMIT.to_string();
        let search_args = ["search", "--query", query, "--count", &count];
        let (found, installed) = tokio::join!(
            Self::run_query_async(&search_args),
            Self::run_query_async(&["list"]),
        );

        let mut packages = parse_search_table(&found?);
        packages.truncate(SEARCH_LIMIT);
        let installed = installed.map(|out| Self::installed_ids(&out)).unwrap_or_default();
        for pkg in &mut packages {
            pkg.installed = installed.contains(&pkg.name.to_lowercase());
        }
        Ok(packages)
    }

    async fn info(&self, packages: &[&str]) -> Result<Vec<Package>> {
        let mut results = vec![];
        for id in packages {
            let out = Self::run_query_async(&["show", "--id", id, "-e"]).await?;
            if let Some(pkg) = parse_show(&out) {
                results.push(pkg);
            }
        }

        // One `winget list` for the installed marks, whatever the count.
        if !results.is_empty() {
            let installed = Self::run_query_async(&["list"])
                .await
                .map(|out| Self::installed_ids(&out))
                .unwrap_or_default();
            for pkg in &mut results {
                pkg.installed = installed.contains(&pkg.name.to_lowercase());
            }
        }
        Ok(results)
    }

    async fn install(&self, packages: &[Package]) -> Result<Vec<InstallResult>> {
        let mut results = vec![];
        for pkg in packages {
            println!("--> Installing {} with winget...", pkg.name);
            let status = util::run_inherit(
                "winget",
                &[
                    "install",
                    "--id",
                    &pkg.name,
                    "--exact",
                    "--accept-package-agreements",
                    "--accept-source-agreements",
                ],
            )
            .context("Failed to run winget install")?;
            results.extend(util::batch_results(&[&pkg.name], &status, "winget install"));
        }
        Ok(results)
    }

    fn is_installed(&self, package: &str) -> Result<bool> {
        let out = Self::run_query(&["list", "--id", package, "-e"])?;
        Ok(parse_list_table(&out)
            .iter()
            .any(|(id, _)| id.eq_ignore_ascii_case(package)))
    }

    fn list_installed(&self) -> Result<Vec<(String, String)>> {
        Ok(parse_list_table(&Self::run_query(&["list"])?))
    }

    async fn check_updates(&self) -> Result<Vec<Package>> {
        let out = Self::run_query_async(&["upgrade"]).await?;
        Ok(parse_upgrade_table(&out))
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

/// Columns of a cell grid a character takes: 2 for East Asian wide and
/// fullwidth characters (CJK, Hangul, fullwidth forms, most emoji), 0 for
/// controls and combining marks, else 1. Both winget and PowerShell pad
/// their tables by this width, not by bytes or chars.
fn char_width(c: char) -> usize {
    let cp = c as u32;
    if c.is_control() || matches!(cp, 0x0300..=0x036F | 0x200B..=0x200F | 0xFE00..=0xFE0F) {
        return 0;
    }
    let wide = matches!(
        cp,
        0x1100..=0x115F
            | 0x2E80..=0x303E
            | 0x3041..=0x33FF
            | 0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xA000..=0xA4CF
            | 0xAC00..=0xD7A3
            | 0xF900..=0xFAFF
            | 0xFE30..=0xFE4F
            | 0xFF00..=0xFF60
            | 0xFFE0..=0xFFE6
            | 0x1F300..=0x1F64F
            | 0x1F900..=0x1F9FF
            | 0x20000..=0x2FFFD
            | 0x30000..=0x3FFFD
    );
    if wide {
        2
    } else {
        1
    }
}

/// Drop ANSI escape sequences (`ESC [ ... letter`) some progress output uses.
fn strip_ansi(line: &str) -> std::borrow::Cow<'_, str> {
    if !line.contains('\x1b') {
        return line.into();
    }
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        if c != '\x1b' {
            out.push(c);
            continue;
        }
        if chars.next() == Some('[') {
            for c in chars.by_ref() {
                if c.is_ascii_alphabetic() {
                    break;
                }
            }
        }
    }
    out.into()
}

/// Cut `line` into cells starting at the display columns in `starts`.
/// A character belongs to the column its first cell falls in.
fn split_columns(line: &str, starts: &[usize]) -> Vec<String> {
    let mut cells = vec![String::new(); starts.len()];
    let mut col = 0;
    let mut k = 0;
    for c in line.chars() {
        while k + 1 < starts.len() && col >= starts[k + 1] {
            k += 1;
        }
        if col >= starts[0] {
            cells[k].push(c);
        }
        col += char_width(c);
    }
    cells.iter().map(|c| c.trim().to_string()).collect()
}

/// Split the first fixed-width table in `stdout` (a header row followed by a
/// `----` rule) into its header cells and rows of trimmed cells.
///
/// Column bounds come from the dash runs in the rule when it has gaps
/// (scoop), otherwise from the header words (winget draws one unbroken
/// rule). Bounds are display columns, so wide (CJK) characters and `…`
/// truncation line up. Spinner frames redrawn with `\r` before the table are
/// dropped. Rows end at the first blank line.
fn parse_table_with_header(stdout: &str) -> Option<(Vec<String>, Vec<Vec<String>>)> {
    // Progress spinners are redrawn with `\r`; keep what was drawn last.
    let lines: Vec<std::borrow::Cow<'_, str>> = stdout
        .lines()
        .map(|l| strip_ansi(l.rsplit('\r').next().unwrap_or(l)))
        .collect();
    let is_rule = |l: &str| {
        let t = l.trim();
        t.len() >= 3 && t.chars().all(|c| c == '-' || c == ' ')
    };
    let rule_idx = lines.iter().position(|l| is_rule(l))?;
    if rule_idx == 0 {
        return None;
    }

    let starts_of = |line: &str, mark: fn(char) -> bool| -> Vec<usize> {
        let mut starts = vec![];
        let mut prev_mark = false;
        let mut col = 0;
        for c in line.chars() {
            let m = mark(c);
            if m && !prev_mark {
                starts.push(col);
            }
            prev_mark = m;
            col += char_width(c);
        }
        starts
    };
    let header = &lines[rule_idx - 1];
    let mut starts = starts_of(&lines[rule_idx], |c| c == '-');
    if starts.len() < 2 {
        starts = starts_of(header, |c| !c.is_whitespace());
    }
    if starts.is_empty() {
        return None;
    }

    let rows = lines[rule_idx + 1..]
        .iter()
        .take_while(|line| !line.trim().is_empty())
        .map(|line| split_columns(line, &starts))
        .collect();
    Some((split_columns(header, &starts), rows))
}

/// Rows of the first fixed-width table in `stdout`; see
/// [`parse_table_with_header`]. Shared with the scoop backend.
pub(super) fn parse_table(stdout: &str) -> Vec<Vec<String>> {
    parse_table_with_header(stdout)
        .map(|(_, rows)| rows)
        .unwrap_or_default()
}

/// A winget table row worth keeping: real tables have an Id; footers
/// ("3 upgrades available.", "<additional entries truncated…>") spill into
/// the Name column only, and prose that does reach the Id column has spaces.
fn is_source_id(id: &str) -> bool {
    !id.is_empty() && !id.contains(char::is_whitespace) && !id.ends_with('…')
}

/// winget prefixes approximate installed versions with `<`/`>`.
fn clean_version(v: &str) -> String {
    v.trim_start_matches(['<', '>']).trim().to_string()
}

/// Index of the column titled `title` (English output), else `fallback`.
fn column(header: &[String], title: &str, fallback: Option<usize>) -> Option<usize> {
    header
        .iter()
        .position(|h| h.eq_ignore_ascii_case(title))
        .or(fallback)
}

/// Parse `winget search`: `Name  Id  Version  [Match]  Source`.
fn parse_search_table(stdout: &str) -> Vec<Package> {
    let Some((header, rows)) = parse_table_with_header(stdout) else {
        return vec![];
    };
    let source_col = column(&header, "Source", (header.len() >= 4).then(|| header.len() - 1));
    rows.into_iter()
        .filter_map(|cells| {
            let [name, id, version, ..] = cells.as_slice() else {
                return None;
            };
            if !is_source_id(id) {
                return None;
            }
            let mut pkg = Package::new(id.as_str(), clean_version(version));
            pkg.description = Some(name.clone()).filter(|n| !n.is_empty());
            if let Some(source) = source_col.and_then(|i| cells.get(i)).filter(|s| !s.is_empty()) {
                pkg.extra.categories = vec![source.clone()];
            }
            Some(pkg)
        })
        .collect()
}

/// Parse `winget list` into `(Id, installed version)`. Ids of packages that
/// winget only knows from Add/Remove Programs (`ARP\Machine\...`) can contain
/// spaces; truncated ids (`…`) are kept as shown.
fn parse_list_table(stdout: &str) -> Vec<(String, String)> {
    parse_table(stdout)
        .into_iter()
        .filter_map(|cells| {
            let [_name, id, version, ..] = cells.as_slice() else {
                return None;
            };
            (!id.is_empty() && !version.is_empty()).then(|| (id.clone(), clean_version(version)))
        })
        .collect()
}

/// Parse the `winget upgrade` table: `Name  Id  Version  Available  Source`.
/// Only the first table counts: the one after "require explicit targeting"
/// lists pinned packages that `upgrade --all` leaves alone.
fn parse_upgrade_table(stdout: &str) -> Vec<Package> {
    parse_table(stdout)
        .into_iter()
        .filter_map(|cells| {
            let [name, id, version, available, ..] = cells.as_slice() else {
                return None;
            };
            if !is_source_id(id) || available.is_empty() {
                return None;
            }
            let mut pkg = Package::new(id.as_str(), available.as_str());
            pkg.description = Some(name.clone()).filter(|n| !n.is_empty());
            pkg.installed = true;
            pkg.extra.current_version = Some(clean_version(version)).filter(|v| !v.is_empty());
            Some(pkg)
        })
        .collect()
}

/// Parse `winget show`: a `Found <Name> [<Id>]` line, then `Key: value`
/// lines. A key with an empty value owns the indented lines below it
/// (multi-line descriptions, tag lists, the installer block).
fn parse_show(stdout: &str) -> Option<Package> {
    let mut header: Option<(String, String)> = None;
    let mut fields: Vec<(String, String)> = vec![];

    for raw in stdout.lines() {
        let line = strip_ansi(raw.rsplit('\r').next().unwrap_or(raw));
        let line = line.trim_end();
        if header.is_none() {
            // "Found Git [Git.Git]" (the first word is localized).
            if let Some((head, id)) = line.strip_suffix(']').and_then(|l| l.rsplit_once(" [")) {
                let name = head.trim().split_once(' ').map_or("", |(_, n)| n.trim());
                header = Some((name.to_string(), id.trim().to_string()));
            }
            continue;
        }
        if line.is_empty() {
            continue;
        }
        if line.starts_with(char::is_whitespace) {
            if let Some((_, value)) = fields.last_mut() {
                if !value.is_empty() {
                    value.push('\n');
                }
                value.push_str(line.trim());
            }
            continue;
        }
        if let Some((key, value)) = line.split_once(':') {
            fields.push((key.trim().to_string(), value.trim().to_string()));
        }
    }

    let (name, id) = header?;
    if id.is_empty() {
        return None;
    }
    let get = |key: &str| {
        fields
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, v)| v.as_str())
            .filter(|v| !v.is_empty())
    };

    let summary = get("Description").or_else(|| get("Short Description"));
    let description = match (name.is_empty(), summary) {
        (false, Some(desc)) => Some(format!("{name} - {desc}")),
        (false, None) => Some(name.clone()),
        (true, desc) => desc.map(str::to_string),
    };

    Some(Package {
        name: id,
        version: get("Version").unwrap_or_default().to_string(),
        description,
        popularity: 0.0,
        installed: false,
        maintainer: get("Publisher").map(str::to_string),
        url: get("Homepage").or_else(|| get("Publisher Url")).map(str::to_string),
        extra: PackageExtra {
            license: get("License").map(|l| vec![l.to_string()]).unwrap_or_default(),
            keywords: get("Tags")
                .map(|t| t.lines().map(str::to_string).collect())
                .unwrap_or_default(),
            ..Default::default()
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SEARCH: &str = concat!("\r   - \r   \\ \r   | \r          \r\n", r"Name                             Id                                Version     Match            Source
------------------------------------------------------------------------------------------------------
Git                              Git.Git                           2.47.1      Moniker: git     winget
GitHub Desktop                   GitHub.GitHubDesktop              3.4.9       Tag: git         winget
Git Extensions                   GitExtensionsTeam.GitExtensions   4.2.1                        winget
Git 凭据管理器（预览版）         Microsoft.GitCredentialManager    2.6.0       Tag: git         winget
GitKraken Desktop - Git GUI wit… Axosoft.GitKraken                 10.5.0                       winget
Git Bash Here                    9NBLGGH4R32N                      Unknown                      msstore
<additional entries truncated due to result limit>
");

    const LIST: &str = r"Name                                    Id                                        Version        Available      Source
----------------------------------------------------------------------------------------------------------------------
Microsoft Edge                          Microsoft.Edge                            131.0.2903.99                 winget
Microsoft Visual C++ 2015-2022 Redistr… Microsoft.VCRedist.2015+.x64              14.40.33810.0  14.42.34433.0  winget
微信                                    Tencent.WeChat                            3.9.12.17                     winget
Windows Subsystem for Linux             MicrosoftCorporationII.WindowsSubsystemF… 2.3.26.0
Steam                                   ARP\Machine\X86\Steam App 1234            < 1.2.3
";

    const UPGRADE: &str = concat!("\r   - \r   \\ \r   | \r          \r\n", r"Name                         Id                            Version        Available      Source
-----------------------------------------------------------------------------------------------
Git                          Git.Git                       2.46.0         2.47.1         winget
微信                         Tencent.WeChat                3.9.11.25      3.9.12.17      winget
Microsoft Visual C++ 2015-2… Microsoft.VCRedist.2015+.x64  14.40.33810.0  14.42.34433.0  winget
3 upgrades available.

The following packages have an upgrade available, but require explicit targeting for upgrade:
Name                         Id                            Version        Available      Source
-----------------------------------------------------------------------------------------------
Discord                      Discord.Discord               1.0.9163       1.0.9175       winget
1 package(s) have pins that prevent upgrade.
");

    #[test]
    fn parses_search_table() {
        let pkgs = parse_search_table(SEARCH);
        let got: Vec<(&str, &str, Option<&str>, &[String])> = pkgs
            .iter()
            .map(|p| {
                (
                    p.name.as_str(),
                    p.version.as_str(),
                    p.description.as_deref(),
                    p.extra.categories.as_slice(),
                )
            })
            .collect();
        let winget = ["winget".to_string()];
        let msstore = ["msstore".to_string()];
        assert_eq!(
            got,
            vec![
                ("Git.Git", "2.47.1", Some("Git"), &winget[..]),
                ("GitHub.GitHubDesktop", "3.4.9", Some("GitHub Desktop"), &winget[..]),
                ("GitExtensionsTeam.GitExtensions", "4.2.1", Some("Git Extensions"), &winget[..]),
                (
                    "Microsoft.GitCredentialManager",
                    "2.6.0",
                    Some("Git 凭据管理器（预览版）"),
                    &winget[..]
                ),
                ("Axosoft.GitKraken", "10.5.0", Some("GitKraken Desktop - Git GUI wit…"), &winget[..]),
                ("9NBLGGH4R32N", "Unknown", Some("Git Bash Here"), &msstore[..]),
            ]
        );
        assert!(parse_search_table("No package found matching input criteria.\n").is_empty());
    }

    #[test]
    fn parses_list_table() {
        assert_eq!(
            parse_list_table(LIST),
            vec![
                ("Microsoft.Edge".to_string(), "131.0.2903.99".to_string()),
                ("Microsoft.VCRedist.2015+.x64".to_string(), "14.40.33810.0".to_string()),
                ("Tencent.WeChat".to_string(), "3.9.12.17".to_string()),
                (
                    "MicrosoftCorporationII.WindowsSubsystemF…".to_string(),
                    "2.3.26.0".to_string()
                ),
                ("ARP\\Machine\\X86\\Steam App 1234".to_string(), "1.2.3".to_string()),
            ]
        );
        let ids = WingetBackend::installed_ids(LIST);
        assert!(ids.contains("tencent.wechat"));
        assert!(parse_list_table("No installed package found matching input criteria.\n").is_empty());
    }

    #[test]
    fn parses_upgrade_table() {
        let pkgs = parse_upgrade_table(UPGRADE);
        let got: Vec<(&str, &str, Option<&str>, Option<&str>)> = pkgs
            .iter()
            .map(|p| {
                (
                    p.name.as_str(),
                    p.version.as_str(),
                    p.extra.current_version.as_deref(),
                    p.description.as_deref(),
                )
            })
            .collect();
        assert_eq!(
            got,
            vec![
                ("Git.Git", "2.47.1", Some("2.46.0"), Some("Git")),
                ("Tencent.WeChat", "3.9.12.17", Some("3.9.11.25"), Some("微信")),
                (
                    "Microsoft.VCRedist.2015+.x64",
                    "14.42.34433.0",
                    Some("14.40.33810.0"),
                    Some("Microsoft Visual C++ 2015-2…")
                ),
            ]
        );
        assert!(pkgs.iter().all(|p| p.installed));
        assert!(parse_upgrade_table("No installed package found matching input criteria.\n").is_empty());
    }

    #[test]
    fn parses_show() {
        let out = "\
\r   - \r   \\ \r   | \r          \r
Found Git [Git.Git]
Version: 2.47.1
Publisher: The Git Development Community
Publisher Url: https://gitforwindows.org/
Author: Johannes Schindelin
Moniker: git
Description: Git for Windows focuses on offering a lightweight, native set of tools.
Homepage: https://gitforwindows.org/
License: GPL-2.0
License Url: https://raw.githubusercontent.com/git-for-windows/git/main/COPYING
Release Notes:
  Changes since Git for Windows v2.47.0(2):
  New Features: Comes with Git v2.47.1.
Tags:
  bash
  cli
  git
Installer:
  Installer Type: inno
  Installer Url: https://github.com/git-for-windows/git/releases/download/Git-2.47.1-64-bit.exe
";
        let pkg = parse_show(out).expect("package");
        assert_eq!(pkg.name, "Git.Git");
        assert_eq!(pkg.version, "2.47.1");
        assert_eq!(
            pkg.description.as_deref(),
            Some("Git - Git for Windows focuses on offering a lightweight, native set of tools.")
        );
        assert_eq!(pkg.maintainer.as_deref(), Some("The Git Development Community"));
        assert_eq!(pkg.url.as_deref(), Some("https://gitforwindows.org/"));
        assert_eq!(pkg.extra.license, vec!["GPL-2.0"]);
        assert_eq!(pkg.extra.keywords, vec!["bash", "cli", "git"]);

        // Multi-line description, no homepage.
        let out = "Found Visual Studio Code [Microsoft.VisualStudioCode]\nVersion: 1.95.3\nDescription:\n  Code editing.\n  Redefined.\nPublisher Url: https://code.visualstudio.com\n";
        let pkg = parse_show(out).expect("package");
        assert_eq!(pkg.name, "Microsoft.VisualStudioCode");
        assert_eq!(pkg.description.as_deref(), Some("Visual Studio Code - Code editing.\nRedefined."));
        assert_eq!(pkg.url.as_deref(), Some("https://code.visualstudio.com"));

        assert!(parse_show("No package found matching input criteria.\n").is_none());
    }

    #[test]
    fn splits_by_display_width() {
        assert_eq!(char_width('a'), 1);
        assert_eq!(char_width('…'), 1);
        assert_eq!(char_width('微'), 2);
        assert_eq!(char_width('（'), 2);
        assert_eq!(split_columns("微信  Tencent.WeChat", &[0, 6]), vec!["微信", "Tencent.WeChat"]);
        assert_eq!(strip_ansi("\x1b[2KName"), "Name");
    }
}
