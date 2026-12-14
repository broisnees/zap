//! Small helpers shared by every backend.

use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};

use super::InstallResult;

/// Locate `cmd` on `PATH` without spawning a process.
///
/// The old per-backend `which`/`where` helpers forked a process per probe
/// (20+ forks just to detect managers, and `which` doesn't exist on stock
/// Windows). This walks `PATH` directly and honours `PATHEXT` on Windows.
pub fn find_command(cmd: &str) -> Option<PathBuf> {
    let candidate = Path::new(cmd);
    if candidate.components().count() > 1 {
        return is_executable(candidate).then(|| candidate.to_path_buf());
    }

    let paths = std::env::var_os("PATH")?;
    #[cfg(windows)]
    let exts: Vec<String> = std::env::var("PATHEXT")
        .unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_string())
        .split(';')
        .filter(|e| !e.is_empty())
        .map(|e| e.to_ascii_lowercase())
        .collect();

    for dir in std::env::split_paths(&paths) {
        let full = dir.join(cmd);
        if is_executable(&full) {
            return Some(full);
        }
        #[cfg(windows)]
        for ext in &exts {
            let with_ext = dir.join(format!("{cmd}{ext}"));
            if with_ext.is_file() {
                return Some(with_ext);
            }
        }
    }
    None
}

/// True when `cmd` resolves to an executable on `PATH`.
pub fn command_exists(cmd: &str) -> bool {
    find_command(cmd).is_some()
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

/// Run a command with the terminal attached (output streams to the user).
pub fn run_inherit(program: &str, args: &[&str]) -> Result<ExitStatus> {
    Command::new(program)
        .args(args)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .with_context(|| format!("Failed to run {program}"))
}

/// Map one exit status onto a result per package (most managers act on the
/// whole batch at once, so they all share one outcome).
pub fn batch_results<S: AsRef<str>>(
    names: &[S],
    status: &ExitStatus,
    action: &str,
) -> Vec<InstallResult> {
    let success = status.success();
    names
        .iter()
        .map(|n| InstallResult {
            package: n.as_ref().to_string(),
            success,
            message: (!success).then(|| format!("{action} failed")),
        })
        .collect()
}

/// Compare two version strings loosely: numeric runs compare as numbers,
/// everything else lexically. Good enough to decide "is `a` newer than `b`"
/// across npm/cargo/pip/AUR-style versions without pulling in each ecosystem's
/// exact rules. Epochs (`1:2.0`) are honoured.
pub fn version_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;

    fn split_epoch(v: &str) -> (u64, &str) {
        match v.split_once(':') {
            Some((e, rest)) if e.chars().all(|c| c.is_ascii_digit()) && !e.is_empty() => {
                (e.parse().unwrap_or(0), rest)
            }
            _ => (0, v),
        }
    }

    let (ea, a) = split_epoch(a.trim().trim_start_matches('v'));
    let (eb, b) = split_epoch(b.trim().trim_start_matches('v'));
    if ea != eb {
        return ea.cmp(&eb);
    }

    let tokens = |s: &str| -> Vec<String> {
        let mut out = Vec::new();
        let mut cur = String::new();
        let mut cur_digit = None;
        for ch in s.chars() {
            if !ch.is_ascii_alphanumeric() {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
                cur_digit = None;
                continue;
            }
            let d = ch.is_ascii_digit();
            if cur_digit.is_some_and(|cd| cd != d) {
                out.push(std::mem::take(&mut cur));
            }
            cur.push(ch);
            cur_digit = Some(d);
        }
        if !cur.is_empty() {
            out.push(cur);
        }
        out
    };

    let (ta, tb) = (tokens(a), tokens(b));
    for (x, y) in ta.iter().zip(tb.iter()) {
        let ord = match (x.parse::<u128>(), y.parse::<u128>()) {
            (Ok(nx), Ok(ny)) => nx.cmp(&ny),
            // A number sorts after a word ("1.0.1" > "1.0.rc1").
            (Ok(_), Err(_)) => Ordering::Greater,
            (Err(_), Ok(_)) => Ordering::Less,
            (Err(_), Err(_)) => x.cmp(y),
        };
        if ord != Ordering::Equal {
            return ord;
        }
    }
    // "1.0" vs "1.0.1": the longer one is newer, unless the extra part is a
    // pre-release tag ("1.0-rc1" < "1.0").
    match ta.len().cmp(&tb.len()) {
        Ordering::Equal => Ordering::Equal,
        Ordering::Greater => {
            if ta[tb.len()].parse::<u128>().is_ok() { Ordering::Greater } else { Ordering::Less }
        }
        Ordering::Less => {
            if tb[ta.len()].parse::<u128>().is_ok() { Ordering::Less } else { Ordering::Greater }
        }
    }
}

/// `true` when `candidate` is strictly newer than `installed`.
pub fn is_newer(candidate: &str, installed: &str) -> bool {
    version_cmp(candidate, installed) == std::cmp::Ordering::Greater
}

/// Create a fresh 0700 directory under the system temp dir with an
/// unpredictable name (no symlink/pre-creation races in shared /tmp).
pub fn private_temp_dir(prefix: &str) -> anyhow::Result<std::path::PathBuf> {
    use anyhow::Context;
    use std::time::{SystemTime, UNIX_EPOCH};
    for attempt in 0..16u32 {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        let mut seed = <sha2::Sha256 as sha2::Digest>::new();
        sha2::Digest::update(&mut seed, format!("{}-{nanos}-{attempt}", std::process::id()));
        let tag: String = sha2::Digest::finalize(seed).iter().take(8).map(|b| format!("{b:02x}")).collect();
        let dir = std::env::temp_dir().join(format!("{prefix}-{tag}"));
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        match builder.create(&dir) {
            Ok(()) => return Ok(dir),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e).context("Failed to create a temporary directory"),
        }
    }
    anyhow::bail!("Failed to create a unique temporary directory")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cmp::Ordering::*;

    #[test]
    fn finds_sh_on_path() {
        #[cfg(unix)]
        assert!(command_exists("sh"));
        assert!(!command_exists("definitely-not-a-real-command-zap"));
    }

    #[test]
    fn compares_versions() {
        assert_eq!(version_cmp("1.2.10", "1.2.9"), Greater);
        assert_eq!(version_cmp("1.0", "1.0.0"), Less);
        assert_eq!(version_cmp("1.0-rc1", "1.0"), Less);
        assert_eq!(version_cmp("2:1.0", "1:9.9"), Greater);
        assert_eq!(version_cmp("v0.3.0", "0.3.0"), Equal);
        assert_eq!(version_cmp("1.2.3-1", "1.2.3-2"), Less);
        assert!(is_newer("10.0.0", "9.9.9"));
        assert!(!is_newer("1.0.0", "1.0.0"));
    }
}
