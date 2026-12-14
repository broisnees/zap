use anyhow::{Context, Result};
use async_trait::async_trait;
use futures::stream::{self, StreamExt};
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::Duration;

use super::util::{self, command_exists};
use super::{InstallResult, Package, PackageExtra, PackageManager};

/// Module proxy used when `GOPROXY` can't be read.
const DEFAULT_PROXY: &str = "https://proxy.golang.org";

/// Module proxy requests in flight at once while checking for updates.
const UPDATE_CHECK_CONCURRENCY: usize = 8;

/// Go package manager backend (go install)
pub struct GoBackend {
    client: reqwest::Client,
    /// `go env` read once per run; every listing needs the bin directory.
    env: OnceLock<GoEnv>,
}

/// The parts of `go env` this backend needs.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct GoEnv {
    /// Where `go install` puts binaries: `GOBIN`, else the first `GOPATH`
    /// entry + `/bin`.
    bin_dir: Option<PathBuf>,
    /// First HTTP(S) proxy in `GOPROXY`; `None` when it starts with
    /// `direct`/`off` (nothing we can query without fetching from VCS).
    proxy: Option<String>,
    /// `GONOPROXY` patterns (defaults to `GOPRIVATE`): never sent to a proxy.
    no_proxy: Vec<String>,
}

/// One binary in the bin directory, from `go version -m`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct GoBinary {
    /// Full path of the executable.
    file: PathBuf,
    /// File name without `.exe`.
    binary: String,
    /// Package path (what `go install` takes).
    path: String,
    /// Main module path and version.
    module: String,
    version: String,
}

#[derive(Debug, Deserialize)]
struct ProxyLatest {
    #[serde(rename = "Version")]
    version: String,
}

impl GoBackend {
    pub fn new() -> Result<Self> {
        if !command_exists("go") {
            anyhow::bail!("go is not available on this system");
        }

        let client = reqwest::Client::builder()
            .user_agent(concat!("zap/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(20))
            .build()
            .context("Failed to create HTTP client")?;

        Ok(Self {
            client,
            env: OnceLock::new(),
        })
    }

    /// `go env GOBIN GOPATH GOPROXY GONOPROXY`, one process, cached.
    fn env(&self) -> &GoEnv {
        self.env.get_or_init(|| {
            Command::new("go")
                .args(["env", "GOBIN", "GOPATH", "GOPROXY", "GONOPROXY"])
                .stdin(Stdio::null())
                .output()
                .ok()
                .filter(|o| o.status.success())
                .map(|o| parse_go_env(&String::from_utf8_lossy(&o.stdout)))
                .unwrap_or_default()
        })
    }

    /// Every Go binary in the bin directory with its module and version:
    /// one `go version -m <dir>` (it scans the whole directory).
    fn installed_binaries(&self) -> Result<Vec<GoBinary>> {
        let Some(dir) = self.env().bin_dir.as_ref() else {
            return Ok(vec![]);
        };
        if !dir.is_dir() {
            return Ok(vec![]);
        }
        let output = Command::new("go")
            .args(["version", "-m"])
            .arg(dir)
            .stdin(Stdio::null())
            .output()
            .context("Failed to run go version -m")?;
        // Non-Go files only show up on stderr; stdout still lists the rest.
        Ok(parse_version_m(&String::from_utf8_lossy(&output.stdout)))
    }

    fn proxy(&self) -> &str {
        self.env().proxy.as_deref().unwrap_or(DEFAULT_PROXY)
    }

    /// Latest version of `module` from the module proxy (`/@latest`).
    async fn latest_version(&self, proxy: &str, module: &str) -> Option<String> {
        let url = format!("{proxy}/{}/@latest", escape_module_path(module));
        let response = self.client.get(&url).send().await.ok()?;
        if !response.status().is_success() {
            return None;
        }
        let latest: ProxyLatest = response.json().await.ok()?;
        Some(latest.version).filter(|v| !v.is_empty())
    }

    /// A proxy lookup for something that looks like a module path.
    async fn lookup(&self, module: &str, installed: &HashSet<&str>) -> Option<Package> {
        let version = self.latest_version(self.proxy(), module).await?;
        let mut pkg = Package::new(module, version);
        pkg.installed = installed.contains(module);
        pkg.url = Some(format!("https://pkg.go.dev/{module}"));
        Some(pkg)
    }
}

#[async_trait]
impl PackageManager for GoBackend {
    fn name(&self) -> &str {
        "Go (go install)"
    }

    fn id(&self) -> &str {
        "go"
    }

    async fn search(&self, query: &str) -> Result<Vec<Package>> {
        // There is no public search API: treat the query as a module path.
        if query.len() < 2 || query.contains(char::is_whitespace) {
            return Ok(vec![]);
        }
        let Some(mut pkg) = self.lookup(query, &HashSet::new()).await else {
            return Ok(vec![]);
        };
        pkg.installed = self.is_installed(query).unwrap_or(false);
        Ok(vec![pkg])
    }

    async fn info(&self, packages: &[&str]) -> Result<Vec<Package>> {
        let binaries = self.installed_binaries().unwrap_or_default();
        let installed: HashSet<&str> = binaries
            .iter()
            .flat_map(|b| [b.path.as_str(), b.binary.as_str()])
            .collect();

        let mut results = vec![];
        for pkg_path in packages {
            if let Some(pkg) = self.lookup(pkg_path, &installed).await {
                results.push(pkg);
            }
        }
        Ok(results)
    }

    async fn install(&self, packages: &[Package]) -> Result<Vec<InstallResult>> {
        let mut results = vec![];

        for pkg in packages {
            println!("--> Installing {} with go install...", pkg.name);

            // go install requires @version suffix for modules
            let pkg_spec = if pkg.name.contains('@') {
                pkg.name.clone()
            } else if !pkg.version.is_empty() {
                format!("{}@{}", pkg.name, pkg.version)
            } else {
                format!("{}@latest", pkg.name)
            };

            let status = util::run_inherit("go", &["install", &pkg_spec])
                .context("Failed to run go install")?;
            results.extend(util::batch_results(&[&pkg.name], &status, "go install"));
        }

        Ok(results)
    }

    fn is_installed(&self, package: &str) -> Result<bool> {
        Ok(self
            .installed_binaries()?
            .iter()
            .any(|b| b.path == package || b.binary == package))
    }

    fn list_installed(&self) -> Result<Vec<(String, String)>> {
        let mut list: Vec<(String, String)> = self
            .installed_binaries()?
            .into_iter()
            .map(|b| (b.path, b.version))
            .collect();
        list.sort();
        Ok(list)
    }

    async fn check_updates(&self) -> Result<Vec<Package>> {
        let binaries = self.installed_binaries()?;
        let env = self.env();
        let Some(proxy) = env.proxy.as_deref() else {
            return Ok(vec![]);
        };

        // One request per module, not per binary: golang.org/x/tools alone
        // ships a dozen commands. Private modules never leave the machine.
        let modules: HashSet<String> = binaries
            .iter()
            .filter(|b| !matches_module_patterns(&env.no_proxy, &b.module))
            .map(|b| b.module.clone())
            .collect();

        let latest: HashMap<String, String> = stream::iter(modules)
            .map(|module| async move {
                self.latest_version(proxy, &module)
                    .await
                    .map(|version| (module, version))
            })
            .buffer_unordered(UPDATE_CHECK_CONCURRENCY)
            .filter_map(|found| async move { found })
            .collect()
            .await;

        let mut updates: Vec<Package> = binaries
            .iter()
            .filter_map(|b| {
                let new = latest.get(&b.module)?;
                util::is_newer(new, &b.version).then(|| {
                    let mut pkg = Package::new(b.path.as_str(), new.as_str());
                    pkg.installed = true;
                    pkg.url = Some(format!("https://pkg.go.dev/{}", b.path));
                    pkg.extra = PackageExtra {
                        current_version: Some(b.version.clone()),
                        ..Default::default()
                    };
                    pkg
                })
            })
            .collect();
        updates.sort_by(|a, b| a.name.cmp(&b.name));
        updates.dedup_by(|a, b| a.name == b.name);
        Ok(updates)
    }

    async fn update(&self, packages: &[Package]) -> Result<Vec<InstallResult>> {
        let paths: Vec<String> = if packages.is_empty() {
            println!("--> Checking Go binaries for updates...");
            self.check_updates()
                .await?
                .into_iter()
                .map(|p| p.name)
                .collect()
        } else {
            packages
                .iter()
                .map(|p| p.name.split('@').next().unwrap_or(&p.name).to_string())
                .collect()
        };

        let mut results = vec![];
        for path in paths {
            println!("--> Updating {path} with go install...");
            let status = util::run_inherit("go", &["install", &format!("{path}@latest")])
                .context("Failed to run go install")?;
            results.extend(util::batch_results(&[path], &status, "go install"));
        }
        Ok(results)
    }

    async fn remove(&self, packages: &[String]) -> Result<Vec<InstallResult>> {
        if packages.is_empty() {
            return Ok(vec![]);
        }
        let binaries = self.installed_binaries()?;
        let bin_dir = self.env().bin_dir.clone();

        let mut results = vec![];
        for name in packages {
            let wanted = name.split('@').next().unwrap_or(name);
            let mut files: Vec<PathBuf> = binaries
                .iter()
                .filter(|b| b.path == wanted || b.binary == wanted)
                .map(|b| b.file.clone())
                .collect();

            // Binaries without module info (e.g. `(devel)` builds) can still
            // be removed by their plain file name.
            let plain_name = !wanted.is_empty()
                && !wanted.contains(['/', '\\'])
                && wanted != "."
                && wanted != "..";
            if files.is_empty() && plain_name {
                if let Some(dir) = &bin_dir {
                    files.extend(
                        [wanted.to_string(), format!("{wanted}.exe")]
                            .into_iter()
                            .map(|f| dir.join(f))
                            .filter(|f| f.is_file()),
                    );
                }
            }

            if files.is_empty() {
                results.push(InstallResult {
                    package: name.clone(),
                    success: false,
                    message: Some("not installed by go install".to_string()),
                });
                continue;
            }

            let mut error = None;
            for file in &files {
                match std::fs::remove_file(file) {
                    Ok(()) => println!("--> Removed {}", file.display()),
                    Err(e) => error = Some(format!("failed to remove {}: {e}", file.display())),
                }
            }
            results.push(InstallResult {
                package: name.clone(),
                success: error.is_none(),
                message: error,
            });
        }
        Ok(results)
    }
}

/// Parse `go env GOBIN GOPATH GOPROXY GONOPROXY` (one value per line, empty
/// lines for unset values).
fn parse_go_env(stdout: &str) -> GoEnv {
    let mut lines = stdout.lines().map(str::trim);
    let gobin = lines.next().unwrap_or("");
    let gopath = lines.next().unwrap_or("");
    let goproxy = lines.next().unwrap_or("");
    let gonoproxy = lines.next().unwrap_or("");

    let bin_dir = if gobin.is_empty() {
        // GOPATH is a list joined by the OS path-list separator.
        std::env::split_paths(gopath)
            .find(|p| !p.as_os_str().is_empty())
            .map(|p| p.join("bin"))
    } else {
        Some(PathBuf::from(gobin))
    };

    let proxy = if goproxy.is_empty() {
        Some(DEFAULT_PROXY.to_string())
    } else {
        goproxy
            .split([',', '|'])
            .map(str::trim)
            .next()
            .filter(|p| p.starts_with("https://") || p.starts_with("http://"))
            .map(|p| p.trim_end_matches('/').to_string())
    };

    let no_proxy = gonoproxy
        .split(',')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(str::to_string)
        .collect();

    GoEnv {
        bin_dir,
        proxy,
        no_proxy,
    }
}

/// Parse `go version -m <dir>` (detail lines are tab-indented and
/// tab-separated):
///
/// ```text
/// /home/u/go/bin/gopls: go1.22.0
///     path  golang.org/x/tools/gopls
///     mod   golang.org/x/tools/gopls  v0.15.0  h1:abc=
///     dep   golang.org/x/mod          v0.15.0  h1:...
/// ```
///
/// Binaries without a `mod` line or with a `(devel)` version are skipped:
/// there is nothing to compare them against.
fn parse_version_m(stdout: &str) -> Vec<GoBinary> {
    struct Block {
        file: String,
        path: Option<String>,
        module: Option<(String, String)>,
    }

    fn finish(block: Option<Block>, out: &mut Vec<GoBinary>) {
        let Some(Block {
            file,
            path: Some(path),
            module: Some((module, version)),
        }) = block
        else {
            return;
        };
        if version == "(devel)" || version.is_empty() {
            return;
        }
        let name = file.rsplit(['/', '\\']).next().unwrap_or(&file);
        let binary = match name.len().checked_sub(4) {
            Some(cut) if name.is_char_boundary(cut) && name[cut..].eq_ignore_ascii_case(".exe") => {
                &name[..cut]
            }
            _ => name,
        }
        .to_string();
        out.push(GoBinary {
            file: PathBuf::from(&file),
            binary,
            path,
            module,
            version,
        });
    }

    let mut out = vec![];
    let mut block: Option<Block> = None;
    for line in stdout.lines() {
        let line = line.trim_end_matches('\r');
        if line.is_empty() {
            continue;
        }
        if !line.starts_with(char::is_whitespace) {
            finish(block.take(), &mut out);
            block = line.rsplit_once(": ").map(|(file, _go)| Block {
                file: file.to_string(),
                path: None,
                module: None,
            });
            continue;
        }
        let Some(b) = block.as_mut() else { continue };
        let mut fields = line.trim_start().split('\t');
        match (fields.next(), fields.next(), fields.next()) {
            (Some("path"), Some(path), _) => b.path = Some(path.to_string()),
            (Some("mod"), Some(module), Some(version)) => {
                b.module = Some((module.to_string(), version.to_string()))
            }
            _ => {}
        }
    }
    finish(block, &mut out);
    out
}

/// Escape a module path for the module proxy protocol: every uppercase
/// letter becomes `!` + its lowercase (`BurntSushi` → `!burnt!sushi`).
fn escape_module_path(module: &str) -> String {
    let mut out = String::with_capacity(module.len() + 4);
    for c in module.chars() {
        if c.is_ascii_uppercase() {
            out.push('!');
            out.push(c.to_ascii_lowercase());
        } else {
            out.push(c);
        }
    }
    out
}

/// Go's `GOPRIVATE`/`GONOPROXY` matching: a pattern matches when it globs
/// a leading run of the module path's elements (`*.corp.com`, `github.com/me`).
fn matches_module_patterns(patterns: &[String], module: &str) -> bool {
    patterns.iter().any(|pattern| {
        let pattern = pattern.trim_matches('/');
        let elems = pattern.split('/').count();
        if module.split('/').count() < elems {
            return false;
        }
        // Byte length of the module's first `elems` path elements.
        let end: usize = module
            .split('/')
            .take(elems)
            .enumerate()
            .map(|(i, part)| part.len() + usize::from(i > 0))
            .sum();
        glob_match(pattern.as_bytes(), &module.as_bytes()[..end])
    })
}

/// `path.Match` without character classes: `*` and `?` never cross `/`.
fn glob_match(pattern: &[u8], s: &[u8]) -> bool {
    match pattern.split_first() {
        None => s.is_empty(),
        Some((b'*', rest)) => (0..=s.len())
            .take_while(|&i| i == 0 || s[i - 1] != b'/')
            .any(|i| glob_match(rest, &s[i..])),
        Some((b'?', rest)) => {
            matches!(s.split_first(), Some((c, tail)) if *c != b'/' && glob_match(rest, tail))
        }
        Some((p, rest)) => {
            matches!(s.split_first(), Some((c, tail)) if c == p && glob_match(rest, tail))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_version_m() {
        let out = "\
/home/u/go/bin/gopls: go1.22.0
\tpath\tgolang.org/x/tools/gopls
\tmod\tgolang.org/x/tools/gopls\tv0.15.0\th1:abc=
\tdep\tgolang.org/x/mod\tv0.15.0\th1:def=
\tbuild\t-compiler=gc
/home/u/go/bin/mytool: go1.22.0
\tpath\texample.com/mytool
\tmod\texample.com/mytool\t(devel)\t
\tbuild\t-compiler=gc
/home/u/go/bin/stringer: go1.21.5
\tpath\tgolang.org/x/tools/cmd/stringer
\tmod\tgolang.org/x/tools\tv0.16.1\th1:xyz=
\tdep\tgolang.org/x/mod\tv0.14.0\th1:...
/home/u/go/bin/nomod: go1.22.0
\tpath\tcommand-line-arguments
\tbuild\t-compiler=gc
C:\\Users\\u\\go\\bin\\toml-test.EXE: go1.22.0
\tpath\tgithub.com/BurntSushi/toml/cmd/toml-test
\tmod\tgithub.com/BurntSushi/toml\tv1.3.2\th1:o7I=
\t=>\tgithub.com/BurntSushi/toml\tv1.3.0\th1:aaa=
";
        let got = parse_version_m(out);
        let summary: Vec<(&str, &str, &str, &str)> = got
            .iter()
            .map(|b| (b.binary.as_str(), b.path.as_str(), b.module.as_str(), b.version.as_str()))
            .collect();
        assert_eq!(
            summary,
            vec![
                ("gopls", "golang.org/x/tools/gopls", "golang.org/x/tools/gopls", "v0.15.0"),
                ("stringer", "golang.org/x/tools/cmd/stringer", "golang.org/x/tools", "v0.16.1"),
                (
                    "toml-test",
                    "github.com/BurntSushi/toml/cmd/toml-test",
                    "github.com/BurntSushi/toml",
                    "v1.3.2"
                ),
            ]
        );
        assert_eq!(got[0].file, PathBuf::from("/home/u/go/bin/gopls"));
        assert!(parse_version_m("").is_empty());
    }

    #[test]
    fn escapes_module_paths() {
        assert_eq!(escape_module_path("github.com/BurntSushi/toml"), "github.com/!burnt!sushi/toml");
        assert_eq!(escape_module_path("golang.org/x/tools/gopls"), "golang.org/x/tools/gopls");
        assert_eq!(escape_module_path("github.com/Azure/AKS"), "github.com/!azure/!a!k!s");
    }

    #[test]
    fn resolves_bin_dir_from_go_env() {
        // GOBIN wins.
        let env = parse_go_env("/opt/gobin\n/home/u/go\nhttps://proxy.golang.org,direct\n\n");
        assert_eq!(env.bin_dir, Some(PathBuf::from("/opt/gobin")));
        assert_eq!(env.proxy.as_deref(), Some("https://proxy.golang.org"));
        assert!(env.no_proxy.is_empty());

        // Empty GOBIN: first GOPATH entry + bin.
        let sep = if cfg!(windows) { ';' } else { ':' };
        let out = format!("\n/home/u/go{sep}/srv/go\nhttps://goproxy.cn/|direct\ngit.corp.com,*.internal\n");
        let env = parse_go_env(&out);
        assert_eq!(env.bin_dir, Some(PathBuf::from("/home/u/go").join("bin")));
        assert_eq!(env.proxy.as_deref(), Some("https://goproxy.cn"));
        assert_eq!(env.no_proxy, vec!["git.corp.com", "*.internal"]);

        // Windows line endings, proxy disabled.
        let env = parse_go_env("\r\n/home/u/go\r\noff\r\n\r\n");
        assert_eq!(env.bin_dir, Some(PathBuf::from("/home/u/go").join("bin")));
        assert_eq!(env.proxy, None);
        assert_eq!(parse_go_env("\n\ndirect\n").proxy, None);
        assert_eq!(parse_go_env("").bin_dir, None);
    }

    #[test]
    fn matches_private_module_patterns() {
        let pats = vec!["git.corp.com".to_string(), "*.internal".to_string(), "github.com/me".to_string()];
        assert!(matches_module_patterns(&pats, "git.corp.com/team/tool"));
        assert!(matches_module_patterns(&pats, "git.corp.com"));
        assert!(matches_module_patterns(&pats, "svc.internal/x"));
        assert!(matches_module_patterns(&pats, "github.com/me/tool"));
        assert!(!matches_module_patterns(&pats, "github.com/meow/tool"));
        assert!(!matches_module_patterns(&pats, "golang.org/x/tools"));
        assert!(!matches_module_patterns(&[], "golang.org/x/tools"));
    }
}
