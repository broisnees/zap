//! Parallel, verified downloads.
//!
//! Used by self-update and by backends that can prefetch package archives
//! (apt) so many files come down at once instead of one after another. Every
//! file is written to `<dest>.part`, hash-checked when a hash is known, and only
//! then renamed into place — a half-written or tampered file is never left at
//! `dest`.

use anyhow::{bail, Context, Result};
use futures::StreamExt;
use indicatif::{ProgressBar, ProgressStyle};
use sha2::{Digest, Sha256, Sha512};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncWriteExt;

/// Default number of simultaneous downloads. Override with
/// `ZAP_PARALLEL_DOWNLOADS` (1 effectively disables parallelism).
pub const DEFAULT_CONCURRENCY: usize = 8;

/// Expected digest of a download.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Checksum {
    Sha256(String),
    Sha512(String),
}

impl Checksum {
    /// Parse apt-style `SHA256:abcd…` / `SHA512:…`. Unknown or weak algorithms
    /// (MD5, SHA1) yield `None` — the caller's tool verifies those itself.
    pub fn parse_prefixed(s: &str) -> Option<Self> {
        let (algo, hex) = s.split_once(':')?;
        let hex = hex.trim().to_ascii_lowercase();
        match algo.to_ascii_uppercase().as_str() {
            "SHA256" => Some(Self::Sha256(hex)),
            "SHA512" => Some(Self::Sha512(hex)),
            _ => None,
        }
    }
}

enum Hasher {
    None,
    Sha256(Sha256),
    Sha512(Sha512),
}

impl Hasher {
    fn for_checksum(c: Option<&Checksum>) -> Self {
        match c {
            None => Self::None,
            Some(Checksum::Sha256(_)) => Self::Sha256(Sha256::new()),
            Some(Checksum::Sha512(_)) => Self::Sha512(Sha512::new()),
        }
    }
    fn update(&mut self, data: &[u8]) {
        match self {
            Self::None => {}
            Self::Sha256(h) => h.update(data),
            Self::Sha512(h) => h.update(data),
        }
    }
    fn finish_hex(self) -> Option<String> {
        match self {
            Self::None => None,
            Self::Sha256(h) => Some(hex(&h.finalize())),
            Self::Sha512(h) => Some(hex(&h.finalize())),
        }
    }
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::with_capacity(bytes.len() * 2), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

/// SHA-256 of a file on disk, as lowercase hex.
pub fn sha256_file(path: &Path) -> Result<String> {
    use std::io::Read;
    let mut file = std::fs::File::open(path)
        .with_context(|| format!("Failed to open {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex(&hasher.finalize()))
}

/// One file to fetch.
#[derive(Debug, Clone)]
pub struct DownloadItem {
    pub url: String,
    pub dest: PathBuf,
    /// Expected size in bytes, if known (drives the progress bar and a cheap
    /// early sanity check).
    pub size: Option<u64>,
    pub checksum: Option<Checksum>,
}

/// Outcome per item, in the same order as the input.
pub struct DownloadOutcome {
    pub item: DownloadItem,
    pub result: Result<()>,
}

/// Number of simultaneous downloads to use.
pub fn concurrency() -> usize {
    std::env::var("ZAP_PARALLEL_DOWNLOADS")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(DEFAULT_CONCURRENCY)
        .min(32)
}

/// HTTP client tuned for large downloads: connect timeout, a per-read stall
/// timeout instead of a total timeout (a 200 MB file on a slow link is fine;
/// a connection that stops sending bytes for 30 s is not).
pub fn client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent(concat!("zap/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(Duration::from_secs(30))
        .build()
        .context("Failed to create HTTP client")
}

/// Download every item, `concurrency` at a time, with one aggregate progress
/// bar. Never fails as a whole: per-item errors are returned so callers can
/// fall back (e.g. let apt fetch whatever we couldn't).
pub async fn download_all(
    client: &reqwest::Client,
    items: Vec<DownloadItem>,
    concurrency: usize,
    label: &str,
) -> Vec<DownloadOutcome> {
    if items.is_empty() {
        return Vec::new();
    }

    let total_bytes: u64 = items.iter().filter_map(|i| i.size).sum();
    let count = items.len();
    let bar = Arc::new(progress_bar(total_bytes, count, label));

    let mut outcomes: Vec<(usize, DownloadOutcome)> = futures::stream::iter(
        items.into_iter().enumerate(),
    )
    .map(|(idx, item)| {
        let client = client.clone();
        let bar = Arc::clone(&bar);
        async move {
            let result = fetch_with_retry(&client, &item, &bar).await;
            if result.is_ok() {
                bar.set_message(format!("{}", file_name(&item.dest)));
            }
            (idx, DownloadOutcome { item, result })
        }
    })
    .buffer_unordered(concurrency.max(1))
    .collect()
    .await;

    let ok = outcomes.iter().filter(|(_, o)| o.result.is_ok()).count();
    bar.finish_and_clear();
    let downloaded = bar.position();
    let secs = bar.elapsed().as_secs_f64().max(0.001);
    if ok > 0 {
        println!(
            "  {} {} {} in {:.1}s ({}/s, {} parallel)",
            colored::Colorize::green("↓"),
            ok,
            if ok == 1 { "file" } else { "files" },
            secs,
            indicatif::HumanBytes((downloaded as f64 / secs) as u64),
            concurrency.min(count),
        );
    }

    outcomes.sort_by_key(|(i, _)| *i);
    outcomes.into_iter().map(|(_, o)| o).collect()
}

fn progress_bar(total_bytes: u64, count: usize, label: &str) -> ProgressBar {
    let bar = if total_bytes > 0 {
        ProgressBar::new(total_bytes)
    } else {
        ProgressBar::new_spinner()
    };
    let template = if total_bytes > 0 {
        "  {spinner:.cyan} {prefix} [{bar:28.cyan/blue}] {bytes}/{total_bytes} {binary_bytes_per_sec} {wide_msg:.dim}"
    } else {
        "  {spinner:.cyan} {prefix} {bytes} {binary_bytes_per_sec} {wide_msg:.dim}"
    };
    if let Ok(style) = ProgressStyle::with_template(template) {
        bar.set_style(style.progress_chars("━╸ "));
    }
    bar.set_prefix(format!("{label} {count} {}", if count == 1 { "file" } else { "files" }));
    // Redraw at most ~10×/s: cheap, and nothing ticks once the bar is done.
    bar.enable_steady_tick(Duration::from_millis(100));
    bar
}

fn file_name(p: &Path) -> String {
    p.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

async fn fetch_with_retry(
    client: &reqwest::Client,
    item: &DownloadItem,
    bar: &ProgressBar,
) -> Result<()> {
    const ATTEMPTS: u32 = 3;
    let mut last_err = None;
    for attempt in 0..ATTEMPTS {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_millis(400 * 2u64.pow(attempt - 1))).await;
        }
        let mut counted = 0u64;
        match fetch_once(client, item, bar, &mut counted).await {
            Ok(()) => return Ok(()),
            Err(e) => {
                // Un-count partial progress so the bar stays honest on retry.
                bar.set_position(bar.position().saturating_sub(counted));
                last_err = Some(e);
            }
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("download failed")))
}

async fn fetch_once(
    client: &reqwest::Client,
    item: &DownloadItem,
    bar: &ProgressBar,
    counted: &mut u64,
) -> Result<()> {
    let resp = client
        .get(&item.url)
        .send()
        .await
        .with_context(|| format!("GET {}", item.url))?;
    if !resp.status().is_success() {
        bail!("GET {} returned {}", item.url, resp.status());
    }

    if let Some(parent) = item.dest.parent() {
        tokio::fs::create_dir_all(parent).await.ok();
    }
    let part = part_path(&item.dest);
    let mut file = tokio::fs::File::create(&part)
        .await
        .with_context(|| format!("Failed to create {}", part.display()))?;

    let mut hasher = Hasher::for_checksum(item.checksum.as_ref());
    let mut written = 0u64;
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.with_context(|| format!("Reading {}", item.url))?;
        hasher.update(&chunk);
        file.write_all(&chunk).await?;
        written += chunk.len() as u64;
        *counted += chunk.len() as u64;
        bar.inc(chunk.len() as u64);
    }
    file.flush().await?;
    drop(file);

    let verify = || -> Result<()> {
        if let Some(expected) = item.size {
            if expected != written {
                bail!("size mismatch: expected {expected} bytes, got {written}");
            }
        }
        if let Some(expected) = &item.checksum {
            let want = match expected {
                Checksum::Sha256(h) | Checksum::Sha512(h) => h,
            };
            let got = hasher.finish_hex().unwrap_or_default();
            if &got != want {
                bail!("checksum mismatch for {}", file_name(&item.dest));
            }
        }
        Ok(())
    };
    if let Err(e) = verify() {
        let _ = tokio::fs::remove_file(&part).await;
        return Err(e);
    }

    tokio::fs::rename(&part, &item.dest)
        .await
        .with_context(|| format!("Failed to move {} into place", part.display()))?;
    Ok(())
}

fn part_path(dest: &Path) -> PathBuf {
    let mut name = dest.file_name().unwrap_or_default().to_os_string();
    name.push(".part");
    dest.with_file_name(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_prefixed_checksums() {
        assert_eq!(
            Checksum::parse_prefixed("SHA256:ABCD"),
            Some(Checksum::Sha256("abcd".into()))
        );
        assert_eq!(
            Checksum::parse_prefixed("SHA512:ff"),
            Some(Checksum::Sha512("ff".into()))
        );
        assert_eq!(Checksum::parse_prefixed("MD5Sum:abcd"), None);
        assert_eq!(Checksum::parse_prefixed("nonsense"), None);
    }

    #[test]
    fn hashes_files() {
        let dir = std::env::temp_dir().join(format!("zap-hash-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("x");
        std::fs::write(&f, b"abc").unwrap();
        assert_eq!(
            sha256_file(&f).unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        std::fs::remove_dir_all(&dir).ok();
    }
}
