# PacMagic 🪄

A universal, extensible package manager wrapper written in Rust.

## Vision

PacMagic aims to provide a unified interface for package management across all platforms and package managers, with:

- **Universal Support**: Works with brew, apt, pacman, dnf, winget, pkg, apk, and more
- **Extensible Architecture**: Easy to add new package managers via trait-based plugins
- **Flexible Paradigms**: Supports different package management paradigms (AUR, PPAs, dist-updates, etc.)
- **Customizable**: Configure your own command aliases and workflows
- **Clean API**: Use as a library or CLI tool

## Architecture

PacMagic uses a trait-based plugin architecture:

```
┌─────────────────────────────────────────────┐
│           CLI / API Interface               │
├─────────────────────────────────────────────┤
│         Command Router & Config             │
├─────────────────────────────────────────────┤
│         Core Traits & Abstractions          │
├──────────┬──────────┬──────────┬──────────┬────────────┤
│   apt    │  pacman  │   paru   │   brew   │   winget   │
│ adapter  │ adapter  │ adapter  │  adapter │  adapter   │
└──────────┴──────────┴──────────┴──────────┴────────────┘
```

## Status

🚧 **Early Development** - This project is in the design and proof-of-concept phase.

### Supported Package Managers (current)

- **APT** (Debian/Ubuntu)
- **Pacman** (Arch Linux)
- **Paru** (Arch Linux AUR helper)
- **Homebrew** (macOS)
- **Winget** (Windows)
- **NixOS** (flake-based system configurations; see [NixOS](#nixos))
- **Nix profiles** (`nix profile`, on NixOS or any system with Nix; see [Nix profiles](#nix-profiles))

## Design Principles

1. **Trait-Based**: Package managers implement core traits for operations
2. **Plugin System**: New package managers are plugins, not core modifications
3. **Type-Safe**: Leverage Rust's type system for correctness
4. **Zero-Copy Where Possible**: Minimize allocations and copies
5. **Error Transparency**: Clear error messages that help users understand what went wrong

## Quick Start

### Installation

```bash
cargo install --path .
```

### Usage

```bash
# Install packages
pacmagic install nginx

# Search for packages
pacmagic search python

# Update package database
pacmagic update

# Upgrade all packages
pacmagic upgrade

# Remove packages
pacmagic remove nginx

# List installed packages
pacmagic list

# Show package info
pacmagic info nginx

# Only official repositories, or only user repositories (e.g. the AUR)
pacmagic install --user paru-bin
pacmagic search --official python
pacmagic list --user

# Skip confirmation prompts (-y, --yes, or --noconfirm)
pacmagic upgrade --noconfirm
```

`--official`/`--user` apply to `install`, `upgrade`, `search`, `list` and `info`, and are ignored by other commands. Support depends on the package manager: paru supports both everywhere; pacman supports `--official` everywhere and `--user` only for `list` (foreign packages). apt, brew, winget and nixos don't support them yet.

### Configuration

Initialize a configuration file:

```bash
pacmagic init-config
```

Edit `~/.config/pacmagic/config.toml` (Linux) or `~/Library/Application Support/pacmagic/config.toml` (macOS) to customize behavior.

Set `no_confirm = true` under `[general]` to skip confirmation prompts by default; `--confirm` keeps them for a single run. On paru this also skips AUR review prompts, so PKGBUILDs get built unreviewed. Auto-confirming also answers yes to the `update-and-ask` upgrade prompt.

### NixOS

On NixOS, pacmagic installs by editing the system configuration rather than running an imperative command. It keeps the packages it manages in `pacmagic-packages.json` at the root of your system flake and applies each change with one `nixos-rebuild switch`. It never edits your own Nix files and runs no git command that writes. Set it up once:

```bash
pacmagic init-nixos           # or: pacmagic init-nixos --flake ~/nixos
```

This creates `pacmagic-packages.json` and the `pacmagic.nix` module that reads it, next to `flake.nix` (by default where `/etc/nixos/flake.nix` points), then prints the steps left to you: add `./pacmagic.nix` to your configuration's `imports`, `git add` both files (a flake ignores untracked files), and, with `--flake`, set `flake` in your config. Rebuilds use `nixos-rebuild --sudo`, which needs NixOS 25.05 or later.

Run `pacmagic init-nixos` again after upgrading pacmagic: if a newer pacmagic needs more of the module and you have not changed `pacmagic.nix`, it updates it; if you have, it leaves it alone and prints what to add.

- `install` checks each name against your flake's own nixpkgs before changing anything, skips packages already declared elsewhere in your configuration, and rebuilds once per command. Names are attribute paths: `ripgrep`, `python3Packages.requests`.
- `install --unfree <pkg>` installs an unfree package your configuration does not allow, by allowing just that package and its unfree dependencies (`steam` also needs `steam-unwrapped`) through `nixpkgs.config.allowUnfreePackages`. That adds to your own `allowUnfreePackages` or `allowUnfreePredicate` rather than replacing it, and needs NixOS 26.05 or later. `remove` takes the allowance away again. Without `--unfree`, unfree packages are refused unless your configuration already allows them; set `unfree = "allow"`, `"ask"` or `"deny"` under `[package_managers.nixos]` to always allow them, ask each time, or never allow them.
- `remove` only removes packages pacmagic installed; for anything else it points to where it is declared.
- `list` shows the packages pacmagic manages; `list --all` adds those your configuration declares by hand, by package name (which is not always the attribute path) with the file declaring each.
- `adopt <pkg>` moves a package declared by hand under pacmagic: it adds it to pacmagic's list (user or system, as it was declared), rebuilds, and prints the line to delete from your own files (until you do, both declare it, which is harmless). After that, `remove` works on it.
- `update` runs `nix flake update` on the inputs in `update_inputs` (default `nixpkgs` only); `upgrade` with no packages also rebuilds. Upgrading a single package is not supported: versions follow the flake lock.
- `search` uses the nixpkgs your flake pins (the first search evaluates all of it and can take a minute); its terms are regular expressions. `info` and `files` work on any package, installed or not; `files` may download or build it first. `owns` names the store path a file or command comes from, like `ripgrep-14.1.1`.
- `clean` (and `autoremove`, since Nix never leaves orphaned dependencies) runs `nix store gc`. It keeps old generations so you can still roll back; delete those yourself with `sudo nix-collect-garbage -d`.
- `check` runs `nix flake check --no-build` on the system flake.
- If a rebuild fails, the package list is restored.

Packages go to your user (`users.users.<you>.packages`) by default; set `scope = "system"` under `[package_managers.nixos]` for `environment.systemPackages`, or `apply = "boot"`/`"none"` to change how changes are applied. See `config.example.toml`. Channel-based (non-flake) systems are not supported yet.

### Nix profiles

The `nix-profile` package manager installs into your own Nix profile with `nix profile`, on NixOS or on any system with Nix 2.20 or later. It needs no setup (pacmagic enables the `nix-command` and `flakes` features for its own commands) and is chosen automatically only where no other package manager is available, so elsewhere ask for it: `pacmagic -p nix-profile install ripgrep`, or set `default_package_manager = "nix-profile"`.

- Packages are attribute paths in the flake set by `flake` under `[package_managers.nix-profile]` (default `nixpkgs` from the flake registry): `ripgrep`, `python3Packages.requests`. `remove`, `upgrade` and `info` take either that path or the profile's own name for the package (`requests`), as `list` shows it.
- `install` on a package already in the profile upgrades it instead of adding a second copy; `--install-behavior` changes that.
- `install --unfree <pkg>` allows an unfree package. Upgrades always allow unfree packages, since they only touch what you installed; both run nix with `--impure`, which also reads your `~/.config/nixpkgs/config.nix`.
- `update` refreshes the configured flake so the next upgrade sees its latest revision; `upgrade` with no packages runs `nix profile upgrade --all`, and each package follows the flake it was installed from.
- `search` evaluates the whole flake, which takes a minute the first time. `files` lists an installed package's files, or downloads (or builds) one that is not installed. `owns` names the profile package a file or command comes from.
- `clean` and `autoremove` run `nix store gc`, keeping old profile versions so you can roll back; `nix profile wipe-history` deletes them. `check` is not supported.

### Shell Completions

PacMagic supports **dynamic shell completions** for bash, fish, and zsh. The completions are context-aware and include:

- **Commands and aliases**: All commands plus any custom aliases from your config
- **Package manager names**: Dynamic completion for `-p/--package-manager` flag
- **Package names**: Dynamic completion for install/remove/upgrade/info commands (with 500ms timeout)
- **Flags and options**: Planned (not yet implemented)

The completions automatically detect your configuration and available package managers, making them fast and accurate.

#### Bash

```bash
# Generate and save completions
pacmagic completions bash > ~/.local/share/bash-completion/completions/pacmagic

# Or for system-wide installation (requires sudo)
sudo pacmagic completions bash > /usr/share/bash-completion/completions/pacmagic
```

If your system uses a different location for bash completions, you may need to adjust the path. Common locations include:
- `~/.bash_completion.d/pacmagic`
- `/etc/bash_completion.d/pacmagic`

After installation, reload your shell or source the completion file:
```bash
source ~/.local/share/bash-completion/completions/pacmagic
```

#### Fish

```fish
# Generate and save completions
pacmagic completions fish > ~/.config/fish/completions/pacmagic.fish
```

After installation, restart your fish shell or run:
```fish
source ~/.config/fish/completions/pacmagic.fish
```

#### Zsh

```zsh
# Generate and save completions
pacmagic completions zsh > ~/.zsh/completions/_pacmagic

# Ensure the completions directory is in your fpath
# Add this to your ~/.zshrc if not already present:
# fpath=(~/.zsh/completions $fpath)

# Then reload completions
autoload -U compinit && compinit
```

Alternatively, if you use Oh My Zsh:
```zsh
pacmagic completions zsh > ~/.oh-my-zsh/completions/_pacmagic
```

## Contributing

Contributions are welcome! See [CONTRIBUTING.md](CONTRIBUTING.md) for the development setup, testing, and PR process, and [ARCHITECTURE.md](ARCHITECTURE.md) for how the codebase is put together.

## Comparison with Existing Tools

| Feature | PacMagic | pacaptr | upt | upm_lib |
|---------|----------|---------|-----|---------|
| Extensible Plugin System | ✅ | ⚠️ | ⚠️ | ⚠️ |
| Custom Aliases | ✅ | ❌ | ❌ | ❌ |
| Library + CLI | ✅ | ❌ | ⚠️ | ✅ |
| AUR/PPA Support | ✅ (planned) | ⚠️ | ❌ | ❌ |
| Clean API | ✅ | ❌ | ⚠️ | ✅ |

## License

MIT
