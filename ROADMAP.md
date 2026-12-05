# PacMagic Roadmap

## Current Status: v0.1.0 (early development)

Completed:
- Core trait-based architecture (`PackageManager`, `Operation`, `OperationOptions`)
- Five package manager adapters: apt, pacman, paru, brew, winget
- TOML configuration system with custom aliases (single and multi-command)
- CLI interface (clap) with dynamic shell completions (bash, fish, zsh)
- Platform detection (OS, Linux distro, rolling-release detection)
- Package-name/search-query validation (injection prevention)
- Pre-update/upgrade policy for installs (`InstallPreUpdateBehavior`)
- `upgrade_reach` and the post-upgrade report of packages left behind (`upgrade_gaps`)
- NixOS adapter: declarative installs into the system flake through a pacmagic-owned package list (`pacmagic init-nixos`)
- Automated releases via release-please: version bumping, `CHANGELOG.md`, GitHub Releases, and binary builds (see `CONTRIBUTING.md`)

## Next up: design & performance refactor

The near-term priority is a refactor focused on **design and performance**, building on the "Current Characteristics" baseline documented in `ARCHITECTURE.md` (synchronous, one subprocess per operation, no caching, hardcoded adapter registry). Scope and specifics to be defined separately.

## Near-term, concretely scoped

Following the existing adapter pattern documented in `CONTRIBUTING.md`:

- [ ] DNF adapter (Fedora, RHEL)
- [ ] Zypper adapter (openSUSE)
- [ ] APK adapter (Alpine Linux)
- [ ] NixOS: channel-based (non-flake) systems, and a `nix-profile` adapter for Nix on other systems
- [ ] Third-party sources, in order: `pacmagic repo list` (moving the repository methods from `PackageManagerExt` into `PackageManager`, where the registry's `dyn` adapters can reach them); `repo add`/`repo remove` for brew taps, winget sources and apt (PPAs, then deb822 sources with per-source keyrings); NixOS packages from flake inputs other than nixpkgs (`install <input>/<attr>`), with `update` moving the inputs they use
- [ ] Publish to crates.io (`cargo publish` gated on release-please's `release_created`, once a `CARGO_REGISTRY_TOKEN` secret is configured)

## Contributing to the Roadmap

Have ideas? Open an issue with the `enhancement` label, or discuss in GitHub Discussions.
