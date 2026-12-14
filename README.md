# zap ⚡

A fast, cross-platform universal package manager that auto-detects your system.

[![Release](https://img.shields.io/github/v/release/broisnees/zap?style=flat-square)](https://github.com/broisnees/zap/releases)
[![License](https://img.shields.io/badge/license-MIT-blue?style=flat-square)](LICENSE)

## Installation

### Quick Install (Recommended)

```bash
curl -fsSL https://raw.githubusercontent.com/broisnees/zap/master/install.sh | bash
```

### Install Specific Version

```bash
curl -fsSL https://raw.githubusercontent.com/broisnees/zap/master/install.sh | bash -s v0.0.5
```

### Manual Download

Download the latest release for your platform from [GitHub Releases](https://github.com/broisnees/zap/releases):

| Platform | Architecture | Download |
|----------|--------------|----------|
| Linux | x86_64 | [zap-x86_64-unknown-linux-gnu.tar.gz](https://github.com/broisnees/zap/releases/latest/download/zap-x86_64-unknown-linux-gnu.tar.gz) |
| Linux | ARM64 | [zap-aarch64-unknown-linux-gnu.tar.gz](https://github.com/broisnees/zap/releases/latest/download/zap-aarch64-unknown-linux-gnu.tar.gz) (from the next release on) |
| macOS | Intel | [zap-x86_64-apple-darwin.tar.gz](https://github.com/broisnees/zap/releases/latest/download/zap-x86_64-apple-darwin.tar.gz) |
| macOS | Apple Silicon | [zap-aarch64-apple-darwin.tar.gz](https://github.com/broisnees/zap/releases/latest/download/zap-aarch64-apple-darwin.tar.gz) |

```bash
# Example: Linux x86_64
curl -LO https://github.com/broisnees/zap/releases/latest/download/zap-x86_64-unknown-linux-gnu.tar.gz
tar -xzf zap-x86_64-unknown-linux-gnu.tar.gz
sudo mv zap /usr/local/bin/
```

### Windows Install (PowerShell)

To install globally on Windows, run PowerShell as Administrator and execute:

```powershell
$dest = "$env:ProgramFiles\zap"
New-Item -ItemType Directory -Force -Path $dest | Out-Null
Invoke-WebRequest https://github.com/broisnees/zap/releases/latest/download/zap-x86_64-pc-windows-msvc.zip -OutFile zap.zip
Expand-Archive zap.zip -DestinationPath $dest -Force
Remove-Item zap.zip
setx PATH "$($env:PATH);$dest"
```

Restart your terminal and `zap.exe` will be available everywhere (e.g., `zap system`).

### Build from Source

```bash
# Clone the repository
git clone https://github.com/broisnees/zap.git
cd zap

# Build and install
cargo install --path . --force
```

## Supported Package Managers

### System Package Managers

| System | Package Manager | Backend Flag | Status |
|--------|-----------------|--------------|--------|
| Arch Linux | pacman + AUR | `-b aur` | ✅ Full support |
| Arch Linux | pacman (repos only) | `-b pacman` | ✅ Full support |
| Manjaro | pacman + AUR | `-b aur` | ✅ Full support |
| EndeavourOS | pacman + AUR | `-b aur` | ✅ Full support |
| Debian | APT | `-b apt` | ✅ Full support |
| Ubuntu | APT | `-b apt` | ✅ Full support |
| Linux Mint | APT | `-b apt` | ✅ Full support |
| Pop!_OS | APT | `-b apt` | ✅ Full support |
| Fedora | DNF | `-b dnf` | ✅ Full support |
| RHEL/CentOS | DNF | `-b dnf` | ✅ Full support |
| Rocky Linux | DNF | `-b dnf` | ✅ Full support |
| AlmaLinux | DNF | `-b dnf` | ✅ Full support |
| openSUSE | zypper | `-b zypper` | ✅ Full support |
| SUSE Linux | zypper | `-b zypper` | ✅ Full support |
| FreeBSD | pkg | `-b pkg` | ✅ Full support |
| macOS | Homebrew | `-b brew` | ✅ Full support |
| Windows 10/11 | winget / Scoop / Chocolatey | `-b winget`, `-b scoop`, `-b choco` | ✅ Full support |

### Universal Package Managers

| Package Manager | Backend Flag | Status |
|-----------------|--------------|--------|
| Flatpak | `-b flatpak` | ✅ Full support |
| Snap | `-b snap` | ✅ Full support |

### Language Package Managers

| Language | Package Manager | Backend Flag | Status |
|----------|-----------------|--------------|--------|
| Python | pip | `-b pip` | ✅ Full support |
| Rust | Cargo | `-b cargo` | ✅ Full support |
| Go | go install | `-b go` | ✅ Full support |
| Node.js | npm | `-b npm` | ✅ Full support |

## Features

- **⚡ Auto-Detection** - Automatically detects your OS and uses the right package manager
- **🔍 Smart Search** - Search packages with live interactive results
- **📦 Unified Interface** - Same commands work across 12+ package managers
- **🎨 Beautiful UI** - Colorful, interactive terminal interface
- **🔄 Multi-Backend** - Switch between package managers with `-b` flag
- **🌍 Cross-Platform** - Works on Linux, macOS, FreeBSD, and more
- **🧰 Self-Bootstrapping** - Installs missing package managers (winget/scoop/choco) and runtimes (Python for pip) on demand
- **🚀 Parallel downloads** - apt archives download 8 at a time (each checked against apt's signed SHA-256); dnf, Homebrew and AUR PKGBUILDs fetch in parallel too
- **⬆️ One-command upgrades** - `zap update --all` checks every package manager at once and upgrades them in one go
- **🔁 Self-update** - `zap self-update` swaps in the latest release in place, checksum-verified

## Usage

### Quick Install
```bash
# Install packages directly (uses auto-detected backend)
zap package1 package2 package3

# Install from a specific backend — the first word can be any backend name
zap flatpak install package1
zap pip install numpy pandas
zap npm install typescript eslint
zap brew install wget          # same as: zap -b brew install wget
```

### Interactive Mode
```bash
# Start interactive live search
zap

# Interactive mode on a specific backend
zap aur
zap npm
zap cargo
```

In interactive mode:
- **Autocomplete suggestions**: Popular developer tools (tmux, vim, git, etc.) are shown when the search is empty
- Type to search (minimum 2 characters for backend search)
- `Space` / `Tab` - Select/deselect package (Shift+Tab selects upward)
- `Ctrl+A` - Select all / deselect all
- `Enter` - Install selected packages (or the highlighted one)
- `Up/Down` / `Ctrl+K/J` - Navigate · `PgUp/PgDn` `Home/End` - Jump
- `Ctrl+W` / `Ctrl+Backspace` - Delete word · `Ctrl+U` - Clear query
- `Esc` - Quit

### Developer Tools Autocomplete
```bash
# View all curated developer tools
zap devtools

# Interactive mode shows suggestions automatically
zap
# (Popular tools like tmux, vim, git, curl, etc. appear when search is empty)
```

The autocomplete feature includes popular developer tools organized by category:
- **Editors**: vim, neovim, emacs, nano, code, sublime-text
- **Terminals**: tmux, screen, zsh, fish, alacritty, kitty
- **Version Control**: git, git-lfs, mercurial, subversion
- **Build Tools**: make, cmake, gcc, clang, rust, go, nodejs, python3
- **Utilities**: htop, tree, jq, fzf, ripgrep, fd, bat, exa, starship, direnv
- **Databases**: postgresql, mysql, sqlite, redis, mongodb
- **Containers**: docker, podman, docker-compose, kubectl
- **Networking**: curl, wget, httpie, netcat, nmap, tcpdump

### Search Packages
```bash
# Search for packages
zap search firefox

# Search with detailed info
zap search -i firefox

# Search with interactive selection
zap search -I firefox

# Search using a specific backend
zap -b flatpak search firefox
```

### Package Info
```bash
# Get detailed package info
zap info neovim

# Info from specific backend
zap -b pip info numpy
```

### Update Packages
```bash
# Upgrade everything from your system package manager (asks first; -y skips)
zap update

# Only see what would be upgraded
zap outdated               # same as: zap update --check

# Upgrade just some packages
zap update tmux nodejs

# Every package manager at once: apt/dnf/pacman+AUR, flatpak, snap, npm, pip, cargo, brew…
zap update --all
zap outdated --all

# One specific manager
zap npm update
zap -b cargo update
```

Upgrades are always done the way each manager expects: `apt-get install --only-upgrade`
(packages keep their "automatically installed" mark), a full `pacman -Syu` on Arch
(never a partial upgrade) followed by rebuilding outdated AUR packages, `dnf upgrade`, and so on.

### Remove Packages
```bash
zap remove ripgrep         # aliases: rm, uninstall
zap npm remove typescript
zap -y remove sl           # no confirmation
```

### Python packages (pip)

zap picks the right way to install for your Python:

- **In a virtualenv / conda env**: `pip install` into that environment.
- **OS-managed Python** (Ubuntu/Debian 23.04+, Fedora 38+, Arch, Homebrew — "externally managed", PEP 668):
  command-line apps are installed with [pipx](https://pipx.pypa.io) (zap offers to install pipx if it's missing),
  and `zap pip update` only touches your pipx apps and user packages, never the OS's own `python3-*` libraries.
  Libraries belong in a virtualenv: `python3 -m venv .venv && . .venv/bin/activate && zap pip install requests`.
- **Anywhere else**: `pip install --user`.

```bash
zap pip install httpie black   # pipx on OS-managed Pythons
zap pip outdated
zap pip update
```

### Shell Completions
```bash
zap completions bash > ~/.local/share/bash-completion/completions/zap
zap completions zsh  > "${fpath[1]}/_zap"
zap completions fish > ~/.config/fish/completions/zap.fish
```

### System Info
```bash
# Show detected system and package manager
zap system
```

### List Available Package Managers
```bash
# Show all available package managers on your system
zap managers
```

### List Installed Packages
```bash
# Show everything installed through the current backend
zap list

# Force a specific backend
zap -b pip list
zap -b npm list
```

### Language Package Managers
```bash
# Search npm interactively
zap npm

# Install npm packages directly
zap npm install typescript eslint

# Search crates.io / Docker Hub
zap cargo search clap
zap docker search nginx

# Fetch detailed info from pip/npm
zap pip info numpy
zap npm info react
```

Use `zap search -I <term>` with `-b npm` or `-b pip` for fuzzy selection inside those ecosystems.

## Commands

| Command | Alias | Description |
|---------|-------|-------------|
| `search <query>` | `s` | Search for packages |
| `install <packages>` | `i`, `add` | Install packages |
| `remove <packages>` | `rm`, `uninstall` | Remove packages |
| `info <package>` | - | Show package details |
| `interactive` | `int` | Interactive mode |
| `update [packages] [--check] [--all]` | `up`, `upgrade` | Upgrade packages |
| `outdated [--all]` | - | List available updates |
| `system` | - | Show system info |
| `managers` | `pm` | List available package managers |
| `list` | `ls` | Show packages installed via current backend |
| `self-update [--check] [--force]` | `selfupdate` | Update zap itself |
| `completions <shell>` | - | Print shell completions |
| `devtools` | - | Show curated developer tools suggestions |

## Global Options

| Option | Short | Description |
|--------|-------|-------------|
| `--backend <backend>` | `-b` | Select specific package manager backend |
| `--yes` | `-y` | Auto-accept all prompts |
| `--help` | `-h` | Show help |
| `--version` | `-V` | Show version |

### Available Backends

```
System:     apt, aur, brew, dnf, pacman, pkg, zypper, winget, scoop, choco
Universal:  flatpak, snap
Language:   cargo, go, pip, npm, deno, pub
```

`zap` will automatically prompt to install missing Windows package managers (winget, Scoop, Chocolatey) or Python for the `pip` backend. Use `-y/--yes` to auto-approve those prompts in non-interactive environments.

## Updating zap

```bash
zap self-update            # download, verify and install the latest release
zap self-update --check    # only tell me if there's a newer one
```

`self-update` downloads the build for your platform, checks its SHA-256 against the
release's `checksums.txt`, runs it once to make sure it works, then replaces the old
binary in a single atomic step (it uses sudo if zap lives in a root-owned directory such
as `/usr/local/bin`; on Windows the old `zap.exe` is moved aside and cleaned up on the next run).
If zap was installed by Homebrew, Nix or a distro package, it tells you to update it there instead.

zap also checks for a new release in the background at most once a day and prints a
one-line notice after your command finishes, so commands never wait on the network.
Set `ZAP_DISABLE_UPDATE_CHECK=1` to turn that off.

Re-running the install script also works and replaces the old binary in place:
`curl -fsSL https://raw.githubusercontent.com/broisnees/zap/master/install.sh | bash`

## How It Works

```
┌─────────────┐     ┌─────────────────┐     ┌─────────────────┐
│   zap CLI   │────▶│  OS Detection   │────▶│ Backend Select  │
└─────────────┘     └─────────────────┘     └─────────────────┘
                                                     │
        ┌────────────────────────────────────────────┼────────────────────────────────────────────┐
        │                                            │                                            │
        ▼                                            ▼                                            ▼
┌───────────────────┐                    ┌───────────────────┐                    ┌───────────────────┐
│  System Backends  │                    │ Universal Backends│                    │Language Backends  │
├───────────────────┤                    ├───────────────────┤                    ├───────────────────┤
│ • apt (Debian)    │                    │ • flatpak         │                    │ • pip (Python)    │
│ • aur (Arch)      │                    │ • snap            │                    │ • cargo (Rust)    │
│ • dnf (Fedora)    │                    └───────────────────┘                    │ • go (Go)         │
│ • zypper (SUSE)   │                                                             └───────────────────┘
│ • pkg (FreeBSD)   │
│ • brew (macOS)    │
│ • pacman (Arch)   │
└───────────────────┘
```

1. **Detection**: `zap` reads `/etc/os-release` and checks for package manager executables
2. **Backend Selection**: Based on the detected OS or `-b` flag, it loads the appropriate backend
3. **Unified Interface**: All backends implement the same trait, providing consistent behavior

## Configuration

### Environment Variables

| Variable | Description | Default |
|----------|-------------|---------|
| `ZAP_PARALLEL_DOWNLOADS` | Simultaneous downloads (apt archives, AUR PKGBUILDs). `1` turns parallel downloads off | `8` |
| `ZAP_DISABLE_UPDATE_CHECK` | Don't check GitHub for a newer zap | unset |
| `ZAP_APT_REFRESH` | Always run `apt-get update` before checking (normally skipped if zap ran it in the last 10 minutes) | unset |
| `GITHUB_TOKEN` / `GH_TOKEN` | Used for release lookups if set (avoids GitHub's anonymous rate limit) | unset |
| `ZAP_INSTALL_DIR` | Installation directory for the install script | `~/.local/bin` |

## Examples

### Installing packages across different systems

```bash
# On Arch Linux (auto-detects AUR)
zap neovim firefox

# On Ubuntu (auto-detects APT)
zap neovim firefox

# On macOS (auto-detects Homebrew)
zap neovim firefox

# On Fedora (auto-detects DNF)
zap neovim firefox
```

### Using specific backends

```bash
# Install a Flatpak app
zap -b flatpak org.mozilla.firefox

# Install a Snap package
zap -b snap firefox

# Install Python packages
zap -b pip numpy pandas matplotlib

# Install Rust crates
zap -b cargo ripgrep bat fd-find

# Install Go tools
zap -b go github.com/junegunn/fzf
```

### Searching across backends

```bash
# Search in AUR
zap -b aur search visual-studio-code

# Search in Flatpak
zap -b flatpak search vscode

# Search in Cargo (crates.io)
zap -b cargo search json
```

## Uninstall

```bash
# If installed via install script
rm ~/.local/bin/zap

# If installed via cargo
cargo uninstall zap

# If installed manually
sudo rm /usr/local/bin/zap
```

## Development

### Requirements
- Rust (stable). No OpenSSL needed: TLS is rustls, so cross-compiling just works.

### Building
```bash
# Debug build
cargo build

# Release build
cargo build --release

# Run tests
cargo test

# Benchmark apt's parallel prefetch (writes into /var/cache/apt/archives via sudo)
ZAP_BENCH_PKG=gimp cargo test --release prefetch_bench -- --ignored --nocapture
```

### Project Structure
```
src/
├── main.rs              # CLI entry point, update/remove flows
├── download.rs          # Parallel, checksum-verified downloads
├── update.rs            # zap self-update + background release check
├── search.rs            # Relevance ranking shared by all backends
├── backend/
│   ├── mod.rs           # PackageManager trait
│   ├── util.rs          # PATH lookup, version comparison, shared helpers
│   ├── multi.rs         # Cross-manager install / update --all
│   ├── sudo.rs          # One sudo prompt per session
│   ├── detect.rs        # OS detection
│   ├── bootstrap.rs     # Package-manager/runtime bootstrap helpers
│   ├── apt.rs           # Debian/Ubuntu backend
│   ├── aur.rs           # Arch Linux AUR backend
│   ├── brew.rs          # macOS Homebrew backend
│   ├── choco.rs         # Windows Chocolatey backend
│   ├── cargo.rs         # Rust Cargo backend
│   ├── dnf.rs           # Fedora/RHEL backend
│   ├── flatpak.rs       # Flatpak backend
│   ├── go.rs            # Go install backend
│   ├── pacman.rs        # Arch Linux pacman backend
│   ├── pip.rs           # Python pip backend
│   ├── pkg.rs           # FreeBSD pkg backend
│   ├── scoop.rs         # Windows Scoop backend
│   ├── snap.rs          # Snap backend
│   ├── winget.rs        # Windows winget backend
│   └── zypper.rs        # openSUSE zypper backend
└── ui/
    └── mod.rs           # TUI components
```

## Contributing

Contributions are welcome! Please feel free to submit a Pull Request.

1. Fork the repository
2. Create your feature branch (`git checkout -b feature/amazing-feature`)
3. Commit your changes (`git commit -m 'Add some amazing feature'`)
4. Push to the branch (`git push origin feature/amazing-feature`)
5. Open a Pull Request

### Adding a New Backend

To add support for a new package manager:

1. Create a new file in `src/backend/` (e.g., `newpm.rs`)
2. Implement the `PackageManager` trait. `check_updates` must parse the manager's own
   "outdated" listing in one call (no process or request per package), fill
   `extra.current_version`, and `update(&[])` means "upgrade everything"
3. Keep output parsing in pure functions with unit tests on real sample output
4. Add the module to `src/backend/mod.rs`, the choice to `main.rs` and `multi.rs`
5. Update OS detection in `detect.rs` if needed

## License

MIT License - see [LICENSE](LICENSE) for details.

## Acknowledgments

- Built with [Rust](https://www.rust-lang.org/) 🦀
- TUI powered by [ratatui](https://github.com/ratatui-org/ratatui)
- Inspired by [yay](https://github.com/Jguer/yay), [paru](https://github.com/Morganamilo/paru), [topgrade](https://github.com/topgrade-rs/topgrade)
