#[cfg(unix)]
use anyhow::{Context, Result};
#[cfg(unix)]
use std::io::{self, Write};
#[cfg(unix)]
use std::process::{Command, ExitStatus, Output, Stdio};
#[cfg(unix)]
use std::sync::OnceLock;

#[cfg(unix)]
/// Global password storage - only set once per session
static SUDO_PASSWORD: OnceLock<String> = OnceLock::new();

#[cfg(unix)]
/// Check if we need sudo (not running as root)
pub fn needs_sudo() -> bool {
    unsafe { libc::geteuid() != 0 }
}

#[cfg(unix)]
/// Prompt for sudo password if not already cached
pub fn ensure_password() -> Result<()> {
    if !needs_sudo() {
        return Ok(()); // Running as root, no password needed
    }

    if SUDO_PASSWORD.get().is_some() {
        return Ok(()); // Already have password
    }

    // First try to see if we already have sudo access (e.g., from recent sudo use)
    let check = Command::new("sudo")
        .args(["-n", "true"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();

    if let Ok(status) = check {
        if status.success() {
            // We have passwordless sudo access, set empty password
            let _ = SUDO_PASSWORD.set(String::new());
            return Ok(());
        }
    }

    // Need to prompt for password
    prompt_password()?;
    Ok(())
}

#[cfg(unix)]
/// Prompt user for their sudo password
fn prompt_password() -> Result<()> {
    println!();
    print!("\x1b[1;33m[sudo]\x1b[0m Password required for installation. Enter password: ");
    io::stdout().flush()?;

    // Read password without echoing
    let password = rpassword::read_password().context("Failed to read password")?;

    // Verify the password works
    let mut child = Command::new("sudo")
        .args(["-S", "-v"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("Failed to spawn sudo")?;

    if let Some(mut stdin) = child.stdin.take() {
        writeln!(stdin, "{}", password)?;
    }

    let status = child.wait().context("Failed to wait for sudo")?;

    if !status.success() {
        anyhow::bail!("Invalid password");
    }

    // Store the password
    let _ = SUDO_PASSWORD.set(password);
    println!("\x1b[1;32m✓\x1b[0m Password verified\n");

    Ok(())
}

#[cfg(unix)]
/// Get the cached password (if any)
fn get_password() -> Option<&'static String> {
    SUDO_PASSWORD.get()
}

#[cfg(unix)]
/// Run a command with sudo, using cached password
pub fn run_sudo(args: &[&str]) -> Result<ExitStatus> {
    ensure_password()?;

    if !needs_sudo() {
        // Running as root, just run the command directly
        let status = Command::new(args[0])
            .args(&args[1..])
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .status()
            .context("Failed to run command")?;
        return Ok(status);
    }

    refresh_credentials()?;
    // `-n`: credentials are cached by the refresh above, so sudo never reads
    // stdin — the command gets the real terminal (the password is never fed
    // into, say, apt's own "Do you want to continue? [Y/n]").
    let status = Command::new("sudo")
        .arg("-n")
        .args(args)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .context("Failed to run sudo command")?;
    Ok(status)
}

#[cfg(unix)]
/// Re-validate sudo's cached credentials (`sudo -S -v` with the password on a
/// pipe that only sudo reads), so the next `sudo -n` runs without prompting
/// even if the timestamp expired during a long operation.
fn refresh_credentials() -> Result<()> {
    let Some(password) = get_password().filter(|p| !p.is_empty()) else {
        return Ok(()); // passwordless sudo
    };
    let mut child = Command::new("sudo")
        .args(["-S", "-v", "-p", ""])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("Failed to spawn sudo")?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = writeln!(stdin, "{}", password);
    }
    if !child.wait().context("Failed to wait for sudo")?.success() {
        anyhow::bail!("sudo rejected the cached password");
    }
    Ok(())
}

#[cfg(unix)]
/// Run a command with sudo and return its output
pub fn run_sudo_output(args: &[&str]) -> Result<Output> {
    ensure_password()?;

    if !needs_sudo() {
        // Running as root, just run the command directly
        let output = Command::new(args[0])
            .args(&args[1..])
            .output()
            .context("Failed to run command")?;
        return Ok(output);
    }

    refresh_credentials()?;
    let output = Command::new("sudo")
        .arg("-n")
        .args(args)
        .stdin(Stdio::null())
        .output()
        .context("Failed to run sudo command")?;
    Ok(output)
}

#[cfg(not(unix))]
use anyhow::{bail, Result};
#[cfg(not(unix))]
use std::process::{ExitStatus, Output};

#[cfg(not(unix))]
pub fn needs_sudo() -> bool {
    false
}

#[cfg(not(unix))]
pub fn ensure_password() -> Result<()> {
    Ok(())
}

#[cfg(not(unix))]
pub fn run_sudo(_args: &[&str]) -> Result<ExitStatus> {
    bail!("sudo is not supported on this platform");
}

#[cfg(not(unix))]
pub fn run_sudo_output(_args: &[&str]) -> Result<Output> {
    bail!("sudo is not supported on this platform");
}

