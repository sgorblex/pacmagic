//! Nix profile adapter.
//!
//! Manages the user's own Nix profile with `nix profile`, the imperative,
//! per-user package manager that comes with Nix on any system, NixOS included.
//! Packages are nixpkgs attribute paths from one flake (`nixpkgs` from the
//! registry unless configured); the profile itself remembers where each one
//! came from, so upgrades follow that.

use super::nixos::{
    format_fields, list_files, search_results, store_package_name, validate_attr_path,
};
use crate::config::PackageManagerConfig;
use crate::core::{
    CommandExecutor, InstallBehavior, Operation, OperationOptions, PacMagicError, Package,
    PackageManager, Result,
};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// The `[package_managers.nix-profile]` settings
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NixProfileSettings {
    /// The flake packages are installed and searched from
    #[serde(default = "default_flake")]
    pub flake: String,
}

fn default_flake() -> String {
    "nixpkgs".to_string()
}

impl Default for NixProfileSettings {
    fn default() -> Self {
        Self {
            flake: default_flake(),
        }
    }
}

impl NixProfileSettings {
    /// Parse the adapter-specific keys of a `[package_managers.nix-profile]` section
    pub fn from_config(config: &PackageManagerConfig) -> std::result::Result<Self, String> {
        let table: toml::Table = config
            .extra
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let settings: Self = toml::Value::Table(table)
            .try_into()
            .map_err(|e| format!("Invalid [package_managers.nix-profile] settings: {}", e))?;
        // The flake reference is joined to attribute paths with '#', and one
        // starting with '-' would reach nix as a flag
        let flake = &settings.flake;
        if flake.is_empty()
            || flake.starts_with('-')
            || flake.contains('#')
            || flake.chars().any(char::is_whitespace)
        {
            return Err(format!(
                "Invalid [package_managers.nix-profile] flake {:?}: give a flake reference such as \"nixpkgs\" or \"github:NixOS/nixpkgs/nixos-unstable\"",
                flake
            ));
        }
        Ok(settings)
    }
}

/// One package in the profile, as `nix profile list --json` describes it
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Element {
    /// `legacyPackages.<system>.<attr path>`; absent for store paths
    #[serde(default)]
    attr_path: Option<String>,
    /// The flake it was installed from, as given
    #[serde(default)]
    original_url: Option<String>,
    #[serde(default)]
    store_paths: Vec<String>,
}

impl Element {
    /// The attribute path it was installed as, without the per-system prefix
    fn attr(&self) -> Option<&str> {
        let path = self.attr_path.as_deref()?;
        let mut parts = path.splitn(3, '.');
        match (parts.next(), parts.next(), parts.next()) {
            (Some("legacyPackages" | "packages"), Some(_system), Some(attr)) => Some(attr),
            _ => Some(path),
        }
    }

    /// The version in its first store path's name, by Nix's own rule: the
    /// name ends at the first `-` followed by a digit
    fn version(&self) -> Option<String> {
        let name = store_package_name(Path::new(self.store_paths.first()?))?;
        let bytes = name.as_bytes();
        (1..bytes.len())
            .find(|&i| bytes[i - 1] == b'-' && bytes[i].is_ascii_digit())
            .map(|i| name[i..].to_string())
    }

    /// Where it came from, for `list --all`
    fn source(&self) -> String {
        match (&self.original_url, self.attr()) {
            (Some(url), Some(attr)) => format!("{}#{}", url, attr),
            (Some(url), None) => url.clone(),
            _ => "store path".to_string(),
        }
    }
}

#[derive(Debug, Deserialize)]
struct Manifest {
    /// A map by name from Nix 2.20; before that, a list by index
    elements: serde_json::Value,
}

/// The profile's packages, by element name
#[derive(Debug, Default)]
struct Profile {
    elements: BTreeMap<String, Element>,
}

impl Profile {
    fn parse(json: &str) -> Result<Self> {
        let manifest: Manifest = serde_json::from_str(json)?;
        if manifest.elements.is_array() {
            return Err(PacMagicError::ExecutionError(
                "This Nix is too old for pacmagic's nix-profile support: it needs Nix 2.20 or later, which names profile elements".to_string(),
            ));
        }
        Ok(Self {
            elements: serde_json::from_value(manifest.elements)?,
        })
    }

    /// The element a name refers to: an element name, or the attribute path
    /// it was installed as (`python3Packages.requests` for `requests`)
    fn resolve(&self, name: &str) -> Option<&str> {
        if let Some((key, _)) = self.elements.get_key_value(name) {
            return Some(key);
        }
        let mut matching = self
            .elements
            .iter()
            .filter(|(_, e)| e.attr() == Some(name))
            .map(|(key, _)| key.as_str());
        match (matching.next(), matching.next()) {
            (Some(key), None) => Some(key),
            _ => None,
        }
    }

    /// Resolve every name, failing with the ones that are not installed
    fn resolve_all<'a>(&'a self, names: &[&str]) -> Result<Vec<&'a str>> {
        let mut found = Vec::new();
        let mut missing = Vec::new();
        for &name in names {
            match self.resolve(name) {
                Some(key) if !found.contains(&key) => found.push(key),
                Some(_) => {}
                None => missing.push(name),
            }
        }
        if missing.is_empty() {
            Ok(found)
        } else {
            Err(PacMagicError::PackageNotFound(format!(
                "not in the Nix profile: {}",
                missing.join(", ")
            )))
        }
    }

    /// The element whose store paths contain `store_dir`
    fn owner_of(&self, store_dir: &Path) -> Option<&str> {
        self.elements
            .iter()
            .find(|(_, e)| e.store_paths.iter().any(|p| Path::new(p) == store_dir))
            .map(|(key, _)| key.as_str())
    }
}

/// Whether this `nix --version` has `nix profile add` (2.30 and later; Lix
/// keeps `install`), rather than only the older name `install`
fn has_profile_add(version_output: &str) -> bool {
    if version_output.contains("Lix") {
        return false;
    }
    let Some(version) = version_output.split_whitespace().last() else {
        return false;
    };
    let mut numbers = version.split('.').map(|n| n.parse::<u32>().unwrap_or(0));
    let major = numbers.next().unwrap_or(0);
    let minor = numbers.next().unwrap_or(0);
    (major, minor) >= (2, 30)
}

/// The store directory a path is in (`/nix/store/<hash>-<name>`)
fn store_dir(path: &Path) -> Option<PathBuf> {
    let entry = path.strip_prefix("/nix/store").ok()?.components().next()?;
    Some(Path::new("/nix/store").join(entry))
}

pub struct NixProfile {
    /// A bad settings section is kept as its error, so it fails only the
    /// nix-profile operations, not the construction of every adapter
    settings: std::result::Result<NixProfileSettings, String>,
}

impl NixProfile {
    pub fn new() -> Self {
        Self {
            settings: Ok(NixProfileSettings::default()),
        }
    }

    pub fn from_config(config: &PackageManagerConfig) -> Self {
        Self {
            settings: NixProfileSettings::from_config(config),
        }
    }

    fn settings(&self) -> Result<&NixProfileSettings> {
        self.settings
            .as_ref()
            .map_err(|e| PacMagicError::ConfigError(e.clone()))
    }

    fn unsupported(&self, op: Operation) -> PacMagicError {
        PacMagicError::OperationNotSupported {
            pm: self.name().to_string(),
            op: op.to_string(),
        }
    }

    fn executor(options: &OperationOptions) -> CommandExecutor {
        CommandExecutor::new(options.dry_run, options.verbose)
            .with_show_commands(options.show_commands)
    }

    /// `nix` with the new CLI enabled, which a default Nix install leaves off
    fn nix() -> Command {
        let mut cmd = Command::new("nix");
        cmd.args(["--extra-experimental-features", "nix-command flakes"]);
        cmd
    }

    /// Let nixpkgs evaluate unfree packages, for `install --unfree` and for
    /// upgrades: the profile only holds packages the user chose to install
    fn allow_unfree(cmd: &mut Command) {
        cmd.env("NIXPKGS_ALLOW_UNFREE", "1").arg("--impure");
    }

    fn installable(&self, attr: &str) -> Result<String> {
        Ok(format!("{}#{}", self.settings()?.flake, attr))
    }

    /// Read the profile; reading never changes anything, so it runs even on
    /// a dry run
    fn profile(&self, options: &OperationOptions) -> Result<Profile> {
        let mut cmd = Self::nix();
        cmd.args(["profile", "list", "--json"]);
        Profile::parse(&CommandExecutor::new(false, options.verbose).execute_capture(cmd)?)
    }

    fn add_subcommand(options: &OperationOptions) -> &'static str {
        let mut cmd = Command::new("nix");
        cmd.arg("--version");
        match CommandExecutor::new(false, options.verbose).execute_capture(cmd) {
            Ok(version) if has_profile_add(&version) => "add",
            _ => "install",
        }
    }

    fn add(&self, packages: &[&str], options: &OperationOptions) -> Result<()> {
        let installables = packages
            .iter()
            .map(|p| self.installable(p))
            .collect::<Result<Vec<_>>>()?;
        let mut cmd = Self::nix();
        cmd.arg("profile")
            .arg(Self::add_subcommand(options))
            .args(&installables);
        if options.allow_unfree {
            Self::allow_unfree(&mut cmd);
        }
        cmd.args(&options.extra_flags);
        Self::executor(options).execute_interactive(cmd)
    }

    fn upgrade_elements(&self, elements: &[&str], options: &OperationOptions) -> Result<()> {
        let mut cmd = Self::nix();
        cmd.args(["profile", "upgrade"]).args(elements);
        Self::allow_unfree(&mut cmd);
        cmd.args(&options.extra_flags);
        Self::executor(options).execute_interactive(cmd)
    }

    fn remove_elements(&self, elements: &[&str], options: &OperationOptions) -> Result<()> {
        let mut cmd = Self::nix();
        cmd.args(["profile", "remove"]).args(elements);
        cmd.args(&options.extra_flags);
        Self::executor(options).execute_interactive(cmd)
    }
}

impl Default for NixProfile {
    fn default() -> Self {
        Self::new()
    }
}

impl PackageManager for NixProfile {
    fn name(&self) -> &str {
        "nix-profile"
    }

    fn command_names(&self) -> &[&str] {
        &["nix"]
    }

    fn is_available(&self) -> bool {
        which::which("nix").is_ok()
    }

    fn priority(&self) -> u8 {
        // Below every system package manager: auto-detected only where Nix is
        // the sole one, and chosen with `-p nix-profile` elsewhere
        20
    }

    fn supports_operation(&self, operation: Operation) -> bool {
        !matches!(operation, Operation::Check | Operation::Adopt)
    }

    fn install(&self, packages: &[&str], options: &OperationOptions) -> Result<()> {
        for package in packages {
            validate_attr_path(package)?;
        }
        let profile = self.profile(options)?;
        let (installed, new): (Vec<&str>, Vec<&str>) =
            packages.iter().partition(|p| profile.resolve(p).is_some());
        let elements = profile.resolve_all(&installed)?;

        match options.install_behavior {
            InstallBehavior::Abort if !installed.is_empty() => Err(PacMagicError::ExecutionError(
                format!("Package(s) already installed: {}", installed.join(", ")),
            )),
            InstallBehavior::Skip | InstallBehavior::Abort => {
                if !installed.is_empty() {
                    log::info!(
                        "Skipping already installed package(s): {}",
                        installed.join(", ")
                    );
                }
                if new.is_empty() {
                    return Ok(());
                }
                self.add(&new, options)
            }
            InstallBehavior::Reinstall => {
                if !elements.is_empty() {
                    self.remove_elements(&elements, options)?;
                }
                self.add(packages, options)
            }
            // Adding a package the profile has would add a second copy that
            // clashes with the first, so bring that one up to date instead
            InstallBehavior::Upgrade | InstallBehavior::Default => {
                if !elements.is_empty() {
                    self.upgrade_elements(&elements, options)?;
                }
                if new.is_empty() {
                    return Ok(());
                }
                self.add(&new, options)
            }
        }
    }

    fn remove(&self, packages: &[&str], options: &OperationOptions) -> Result<()> {
        let profile = self.profile(options)?;
        let elements = profile.resolve_all(packages)?;
        self.remove_elements(&elements, options)
    }

    fn update(&self, options: &OperationOptions) -> Result<()> {
        // The profile has no index of its own: upgrades fetch the flake each
        // element came from. Refresh the configured one now, so the next
        // upgrade sees its latest revision rather than a cached one
        let mut cmd = Self::nix();
        cmd.args(["flake", "metadata", "--refresh"])
            .arg(&self.settings()?.flake);
        Self::executor(options).execute_interactive(cmd)
    }

    fn upgrade(&self, packages: &[&str], options: &OperationOptions) -> Result<()> {
        if packages.is_empty() {
            return self.upgrade_all(options);
        }
        let profile = self.profile(options)?;
        let elements = profile.resolve_all(packages)?;
        self.upgrade_elements(&elements, options)
    }

    fn upgrade_all(&self, options: &OperationOptions) -> Result<()> {
        self.upgrade_elements(&["--all"], options)
    }

    fn search(&self, query: &str, options: &OperationOptions) -> Result<Vec<Package>> {
        let terms: Vec<&str> = query.split_whitespace().collect();
        if terms.is_empty() {
            return Err(PacMagicError::InvalidOperation(
                "Search needs at least one term".to_string(),
            ));
        }
        if terms.iter().any(|t| t.starts_with('-')) {
            return Err(PacMagicError::InvalidOperation(
                "Search terms cannot start with '-'".to_string(),
            ));
        }
        log::info!(
            "Searching {}; the first search evaluates all of it and can take a minute",
            self.settings()?.flake
        );
        let mut cmd = Self::nix();
        cmd.args(["search", "--json"])
            .arg(&self.settings()?.flake)
            .args(&terms);
        let output = Self::executor(options).execute_capture(cmd)?;
        if options.dry_run {
            return Ok(Vec::new());
        }
        search_results(&output, self.name())
    }

    fn list_installed(&self, options: &OperationOptions) -> Result<Vec<Package>> {
        Ok(self
            .profile(options)?
            .elements
            .iter()
            .map(|(name, element)| {
                let mut package = Package::new(name.clone(), self.name().to_string())
                    .with_installed(true)
                    .with_repository(element.source());
                if let Some(version) = element.version() {
                    package = package.with_version(version);
                }
                package
            })
            .collect())
    }

    fn info(&self, packages: &[&str], options: &OperationOptions) -> Result<()> {
        for package in packages {
            validate_attr_path(package)?;
        }
        let profile = self.profile(options)?;
        let mut records = Vec::new();
        for &name in packages {
            let mut cmd = Self::nix();
            cmd.args(["eval", "--json"])
                .arg(self.installable(name)?)
                .arg("--apply")
                .arg(INFO_EXPR);
            let details: InfoDetails = serde_json::from_str(
                &CommandExecutor::new(false, options.verbose).execute_capture(cmd)?,
            )?;
            let installed = match profile.resolve(name) {
                Some(element) if element == name => "yes".to_string(),
                Some(element) => format!("yes, as {}", element),
                None => "no".to_string(),
            };
            records.push(format_fields(&[
                ("Name", Some(name)),
                ("Version", details.version.as_deref()),
                ("Description", details.description.as_deref()),
                ("Homepage", details.homepage.as_deref()),
                ("License", details.license.as_deref()),
                ("Installed", Some(&installed)),
            ]));
        }
        println!("{}", records.join("\n\n"));
        Ok(())
    }

    fn clean(&self, options: &OperationOptions) -> Result<()> {
        let mut cmd = Self::nix();
        cmd.args(["store", "gc"]).args(&options.extra_flags);
        Self::executor(options).execute_interactive(cmd)?;
        // Deliberately not wipe-history: that deletes the ability to roll back
        println!(
            "Old profile versions still keep their packages. To delete them too, losing the \
             ability to roll back to them: nix profile wipe-history"
        );
        Ok(())
    }

    fn files(&self, package: &str, options: &OperationOptions) -> Result<Vec<String>> {
        validate_attr_path(package)?;
        let profile = self.profile(options)?;
        let paths: Vec<String> = match profile.resolve(package) {
            Some(element) => profile.elements[element].store_paths.clone(),
            None => {
                // Not installed: fetch it (or build it) without installing it
                let mut cmd = Self::nix();
                cmd.args(["build", "--no-link", "--print-out-paths"])
                    .arg(self.installable(package)?);
                let output = Self::executor(options).execute_capture(cmd)?;
                output.lines().map(str::to_string).collect()
            }
        };
        let mut files = Vec::new();
        for path in paths {
            list_files(Path::new(&path), &mut files);
        }
        files.sort();
        Ok(files)
    }

    fn check(&self, _options: &OperationOptions) -> Result<()> {
        Err(self.unsupported(Operation::Check))
    }

    fn autoremove(&self, options: &OperationOptions) -> Result<()> {
        // Nothing is ever left orphaned in Nix: a dependency nothing refers to
        // is just a store path that garbage collection deletes
        println!("Nix has no orphaned dependencies; collecting unreferenced store paths instead.");
        self.clean(options)
    }

    fn owns(&self, file_or_command: &str, options: &OperationOptions) -> Result<String> {
        let path = if file_or_command.contains('/') {
            PathBuf::from(file_or_command)
        } else {
            which::which(file_or_command).map_err(|_| {
                PacMagicError::PackageNotFound(format!("no command '{}' in PATH", file_or_command))
            })?
        };
        // Profiles are symlink farms: the real file is in its package's store path
        let real = fs::canonicalize(&path)?;
        let dir = store_dir(&real).ok_or_else(|| {
            PacMagicError::PackageNotFound(format!("{} is not in the Nix store", real.display()))
        })?;
        if let Some(element) = self.profile(options)?.owner_of(&dir) {
            return Ok(element.to_string());
        }
        // In the store but not from the profile, e.g. a NixOS system package
        store_package_name(&real).ok_or_else(|| {
            PacMagicError::PackageNotFound(format!("{} is not in the Nix store", real.display()))
        })
    }
}

/// What `info` evaluates for a package, using builtins only, since
/// `--apply` gets the package without nixpkgs' `lib`
const INFO_EXPR: &str = r#"p: let
  meta = p.meta or { };
  safe = v: let r = builtins.tryEval v; in if r.success then r.value else null;
  toList = v: if builtins.isList v then v else [ v ];
  first = v: if builtins.isList v then (if v == [ ] then null else builtins.head v) else v;
  # Newer nixpkgs nests alternatives: { licenses = [ ... ]; operator = "OR"; }
  licenseName = l:
    if !(builtins.isAttrs l) then toString l
    else if l ? licenses then builtins.concatStringsSep " ${l.operator or "OR"} " (map licenseName l.licenses)
    else l.spdxId or l.fullName or "unknown";
in {
  version = safe (p.version or null);
  description = safe (meta.description or null);
  homepage = safe (first (meta.homepage or null));
  license = safe (builtins.concatStringsSep ", " (map licenseName (toList (meta.license or [ ]))));
}"#;

#[derive(Debug, Default, Deserialize)]
struct InfoDetails {
    #[serde(default)]
    version: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    homepage: Option<String>,
    #[serde(default)]
    license: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIST_JSON: &str = r#"{"elements":{
        "hello":{"active":true,"attrPath":"legacyPackages.x86_64-linux.hello","originalUrl":"flake:nixpkgs","outputs":null,"priority":5,"storePaths":["/nix/store/vmg6xkpgylls4kmzd2di3w4886c34bwp-hello-2.12.3"],"url":"github:NixOS/nixpkgs/abc"},
        "requests":{"active":true,"attrPath":"legacyPackages.x86_64-linux.python3Packages.requests","originalUrl":"flake:nixpkgs","storePaths":["/nix/store/aaaa-python3.13-requests-2.32.3","/nix/store/bbbb-python3.13-requests-2.32.3-dist"]},
        "nix":{"active":true,"priority":5,"storePaths":["/nix/store/q7f0d4m54yj98fcjmbkscw83j82fypnd-nix-2.34.6"]}
    },"version":3}"#;

    fn settings_from(toml_src: &str) -> std::result::Result<NixProfileSettings, String> {
        let config: PackageManagerConfig = toml::from_str(toml_src).unwrap();
        NixProfileSettings::from_config(&config)
    }

    #[test]
    fn test_settings() {
        assert_eq!(settings_from("").unwrap().flake, "nixpkgs");
        assert_eq!(
            settings_from("flake = \"github:NixOS/nixpkgs/nixos-unstable\"")
                .unwrap()
                .flake,
            "github:NixOS/nixpkgs/nixos-unstable"
        );
        for bad in ["\"\"", "\"--impure\"", "\"nixpkgs#hello\"", "\"a b\""] {
            assert!(
                settings_from(&format!("flake = {}", bad)).is_err(),
                "{}",
                bad
            );
        }
        assert!(settings_from("flak = \"nixpkgs\"").is_err());
    }

    #[test]
    fn test_bad_settings_fail_only_nix_profile_operations() {
        let config: PackageManagerConfig = toml::from_str("flake = \"-x\"").unwrap();
        let adapter = NixProfile::from_config(&config);
        assert_eq!(adapter.name(), "nix-profile");
        assert!(matches!(
            adapter.installable("hello"),
            Err(PacMagicError::ConfigError(_))
        ));
    }

    #[test]
    fn test_profile_parse_and_resolve() {
        let profile = Profile::parse(LIST_JSON).unwrap();
        assert_eq!(profile.resolve("hello"), Some("hello"));
        assert_eq!(profile.resolve("requests"), Some("requests"));
        assert_eq!(
            profile.resolve("python3Packages.requests"),
            Some("requests")
        );
        assert_eq!(profile.resolve("ripgrep"), None);
        assert_eq!(
            profile
                .resolve_all(&["hello", "python3Packages.requests", "requests"])
                .unwrap(),
            vec!["hello", "requests"]
        );
        assert!(matches!(
            profile.resolve_all(&["hello", "ripgrep"]),
            Err(PacMagicError::PackageNotFound(m)) if m.contains("ripgrep") && !m.contains("hello")
        ));
    }

    #[test]
    fn test_resolve_ambiguous_attr_path_is_not_guessed() {
        let json = r#"{"elements":{
            "a":{"attrPath":"legacyPackages.x86_64-linux.hello","storePaths":[]},
            "b":{"attrPath":"packages.x86_64-linux.hello","storePaths":[]}
        },"version":3}"#;
        assert_eq!(Profile::parse(json).unwrap().resolve("hello"), None);
    }

    #[test]
    fn test_old_nix_is_refused() {
        let json = r#"{"elements":[{"active":true,"storePaths":[]}],"version":2}"#;
        assert!(matches!(
            Profile::parse(json),
            Err(PacMagicError::ExecutionError(m)) if m.contains("2.20")
        ));
    }

    #[test]
    fn test_element_details() {
        let profile = Profile::parse(LIST_JSON).unwrap();
        let hello = &profile.elements["hello"];
        assert_eq!(hello.version().as_deref(), Some("2.12.3"));
        assert_eq!(hello.source(), "flake:nixpkgs#hello");
        let requests = &profile.elements["requests"];
        assert_eq!(requests.attr(), Some("python3Packages.requests"));
        assert_eq!(requests.version().as_deref(), Some("2.32.3"));
        let nix = &profile.elements["nix"];
        assert_eq!(nix.attr(), None);
        assert_eq!(nix.version().as_deref(), Some("2.34.6"));
        assert_eq!(nix.source(), "store path");
    }

    #[test]
    fn test_owner_of() {
        let profile = Profile::parse(LIST_JSON).unwrap();
        let file = Path::new("/nix/store/bbbb-python3.13-requests-2.32.3-dist/lib/x.whl");
        assert_eq!(
            profile.owner_of(&store_dir(file).unwrap()),
            Some("requests")
        );
        assert_eq!(
            profile.owner_of(Path::new("/nix/store/cccc-other-1.0")),
            None
        );
        assert_eq!(store_dir(Path::new("/usr/bin/ls")), None);
    }

    #[test]
    fn test_has_profile_add() {
        assert!(has_profile_add("nix (Nix) 2.34.6\n"));
        assert!(has_profile_add("nix (Nix) 2.30.0"));
        assert!(has_profile_add("nix (Determinate Nix 3.11.2) 2.31.2"));
        assert!(!has_profile_add("nix (Nix) 2.28.4"));
        assert!(!has_profile_add("nix (Lix, like Nix) 2.93.3"));
        assert!(!has_profile_add(""));
    }

    #[test]
    fn test_operation_support() {
        let adapter = NixProfile::new();
        assert!(adapter.supports_operation(Operation::Install));
        assert!(adapter.supports_operation(Operation::Upgrade));
        assert!(!adapter.supports_operation(Operation::Check));
        assert!(!adapter.supports_operation(Operation::Adopt));
        assert!(adapter.priority() < super::super::nixos::Nixos::new().priority());
    }

    #[test]
    fn test_install_validates_before_running_anything() {
        let adapter = NixProfile::new();
        assert!(matches!(
            adapter.install(&["foo\"bar"], &OperationOptions::default()),
            Err(PacMagicError::InvalidOperation(_))
        ));
    }
}
