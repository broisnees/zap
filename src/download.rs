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
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncWriteExt;

/// Default number of simultaneous downloads. Override with
/// `ZAP_PARALLEL_DOWNLOADS` (1 effectively disables parallelism).
pub const DEFAULT_CONCURRENCY: usize = 8;

/// Expected digest of a download (lowercase hex).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Checksum {
    Sha256(String),
}


enum Hasher {
    None,
    Sha256(Sha256),
}

impl Hasher {
    fn for_checksum(c: Option<&Checksum>) -> Self {
        match c {
            None => Self::None,
            Some(Checksum::Sha256(_)) => Self::Sha256(Sha256::new()),
        }
    }
    fn update(&mut self, data: &[u8]) {
        match self {
            Self::None => {}
            Self::Sha256(h) => h.update(data),
        }
    }
    fn finish_hex(self) -> Option<String> {
        match self {
            Self::None => None,
            Self::Sha256(h) => Some(hex(&h.finalize())),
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
                bar.set_message(file_name(&item.dest).to_string());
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
                // Never leave a half-written file behind, whatever failed.
                let _ = tokio::fs::remove_file(part_path(&item.dest)).await;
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
    // Remove whatever is there (incl. a symlink) and create a new file
    // exclusively, so we never write through a pre-planted link.
    let _ = tokio::fs::remove_file(&part).await;
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&part)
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
            let Checksum::Sha256(want) = expected;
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
    fn hex_encodes_digests() {
        let mut h = Hasher::for_checksum(Some(&Checksum::Sha256(String::new())));
        h.update(b"abc");
        assert_eq!(
            h.finish_hex().as_deref(),
            Some("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
        );
    }

    #[test]
    fn part_files_sit_next_to_destination() {
        assert_eq!(part_path(Path::new("/a/b/x.deb")), PathBuf::from("/a/b/x.deb.part"));
    }
}
