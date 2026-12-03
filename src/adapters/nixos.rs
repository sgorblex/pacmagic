//! NixOS adapter.
//!
//! NixOS has no imperative "install": the installed set is a function of the
//! system configuration. This adapter keeps the packages it manages in a
//! pacmagic-owned JSON file inside the system flake, read by a small module
//! that `pacmagic init-nixos` writes once, and applies every change with
//! `nixos-rebuild`. Hand-written Nix is never edited, and pacmagic runs no git
//! command that writes.

use crate::config::PackageManagerConfig;
use crate::core::{
    CommandExecutor, InstallBehavior, Operation, OperationOptions, PacMagicError, Package,
    PackageManager, Result,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// The file listing the packages pacmagic manages, at the flake root
pub const PACKAGES_FILE: &str = "pacmagic-packages.json";

/// The module that reads [`PACKAGES_FILE`], at the flake root
pub const MODULE_FILE: &str = "pacmagic.nix";

/// Where `nixos-rebuild` looks for the system flake when given none
const DEFAULT_FLAKE_LINK: &str = "/etc/nixos/flake.nix";

/// Which package list of the system configuration new packages go to
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Scope {
    /// `users.users.<name>.packages`
    #[default]
    User,
    /// `environment.systemPackages`
    System,
}

impl std::fmt::Display for Scope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Scope::User => "user",
            Scope::System => "system",
        })
    }
}

/// How a change to the managed packages is applied
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Apply {
    /// `nixos-rebuild switch`
    #[default]
    Switch,
    /// `nixos-rebuild boot`
    Boot,
    /// Only edit the file; the user rebuilds
    None,
}

/// The `[package_managers.nixos]` settings
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NixosSettings {
    /// The system flake's directory (default: where `/etc/nixos/flake.nix` points)
    #[serde(default)]
    pub flake: Option<PathBuf>,

    /// The `nixosConfigurations` attribute (default: the hostname)
    #[serde(default)]
    pub host: Option<String>,

    /// Where new packages go
    #[serde(default)]
    pub scope: Scope,

    /// How changes are applied
    #[serde(default)]
    pub apply: Apply,

    /// The flake inputs `update` moves. Never all of them by default: a flake
    /// may pin inputs that must only move one at a time
    #[serde(default = "default_update_inputs")]
    pub update_inputs: Vec<String>,
}

fn default_update_inputs() -> Vec<String> {
    vec!["nixpkgs".to_string()]
}

impl Default for NixosSettings {
    fn default() -> Self {
        Self {
            flake: None,
            host: None,
            scope: Scope::default(),
            apply: Apply::default(),
            update_inputs: default_update_inputs(),
        }
    }
}

impl NixosSettings {
    /// Parse the adapter-specific keys of a `[package_managers.nixos]` section
    pub fn from_config(config: &PackageManagerConfig) -> std::result::Result<Self, String> {
        let table: toml::Table = config
            .extra
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let settings: Self = toml::Value::Table(table)
            .try_into()
            .map_err(|e| format!("Invalid [package_managers.nixos] settings: {}", e))?;
        // An empty list would make `nix flake update` move every input, and a
        // name starting with '-' would reach nix as a flag
        if settings.update_inputs.is_empty()
            || settings
                .update_inputs
                .iter()
                .any(|i| i.is_empty() || i.starts_with('-'))
        {
            return Err(format!(
                "Invalid [package_managers.nixos] update_inputs {:?}: list one or more flake input names",
                settings.update_inputs
            ));
        }
        Ok(settings)
    }
}

/// The packages pacmagic manages, as stored in [`PACKAGES_FILE`]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagedPackages {
    #[serde(default)]
    pub user: BTreeSet<String>,
    #[serde(default)]
    pub system: BTreeSet<String>,
}

impl ManagedPackages {
    fn scope_mut(&mut self, scope: Scope) -> &mut BTreeSet<String> {
        match scope {
            Scope::User => &mut self.user,
            Scope::System => &mut self.system,
        }
    }

    pub fn contains(&self, name: &str) -> bool {
        self.user.contains(name) || self.system.contains(name)
    }

    pub fn insert(&mut self, scope: Scope, name: &str) {
        self.scope_mut(scope).insert(name.to_string());
    }

    /// Remove a package from whichever list holds it; false if none does
    pub fn remove(&mut self, name: &str) -> bool {
        let in_user = self.user.remove(name);
        let in_system = self.system.remove(name);
        in_user || in_system
    }

    pub fn iter(&self) -> impl Iterator<Item = (Scope, &String)> {
        self.user
            .iter()
            .map(|n| (Scope::User, n))
            .chain(self.system.iter().map(|n| (Scope::System, n)))
    }

    pub fn to_json(&self) -> Result<String> {
        Ok(serde_json::to_string_pretty(self)? + "\n")
    }
}

/// Check that a package name is a nixpkgs attribute path such as `ripgrep` or
/// `python3Packages.requests`.
///
/// Stricter than [`crate::core::validate_package_name`]: names are embedded in
/// a Nix expression (as string literals) when checking them, so quotes,
/// backslashes and `$` must never get through.
pub fn validate_attr_path(name: &str) -> Result<()> {
    let valid_component = |c: &str| {
        !c.is_empty()
            && c.chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '+'))
    };
    if name.starts_with('-') || !name.split('.').all(valid_component) {
        return Err(PacMagicError::InvalidOperation(format!(
            "'{}' is not a nixpkgs attribute path (like ripgrep or python3Packages.requests)",
            name
        )));
    }
    Ok(())
}

/// The system flake and the configuration in it that pacmagic manages
#[derive(Debug, Clone)]
pub struct Flake {
    pub dir: PathBuf,
    pub host: String,
}

impl Flake {
    /// Find the system flake: the configured directory, else where
    /// `/etc/nixos/flake.nix` points, the same default `nixos-rebuild` uses
    pub fn locate(settings: &NixosSettings) -> Result<Self> {
        let dir = match &settings.flake {
            Some(dir) => {
                let dir = expand_tilde(dir);
                if !dir.join("flake.nix").is_file() {
                    return Err(PacMagicError::ConfigError(format!(
                        "No flake.nix in {} (the nixos `flake` setting)",
                        dir.display()
                    )));
                }
                // Absolute, or nix would read `dir#host` as a registry name
                fs::canonicalize(&dir)?
            }
            None => fs::canonicalize(DEFAULT_FLAKE_LINK)
                .ok()
                .and_then(|f| f.parent().map(Path::to_path_buf))
                .ok_or_else(|| {
                    PacMagicError::SetupRequired(format!(
                        "No system flake at {}. Set `flake` under [package_managers.nixos] \
                         (non-flake NixOS systems are not supported yet)",
                        DEFAULT_FLAKE_LINK
                    ))
                })?,
        };

        let host = match &settings.host {
            Some(host) => host.clone(),
            None => fs::read_to_string("/proc/sys/kernel/hostname")
                .map(|h| h.trim().to_string())
                .map_err(|e| {
                    PacMagicError::ConfigError(format!(
                        "Cannot read the hostname ({}); set `host` under [package_managers.nixos]",
                        e
                    ))
                })?,
        };
        if host.is_empty()
            || !host
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        {
            return Err(PacMagicError::ConfigError(format!(
                "'{}' is not a usable nixosConfigurations name; set `host` under [package_managers.nixos]",
                host
            )));
        }

        Ok(Self { dir, host })
    }

    pub fn packages_path(&self) -> PathBuf {
        self.dir.join(PACKAGES_FILE)
    }

    pub fn module_path(&self) -> PathBuf {
        self.dir.join(MODULE_FILE)
    }

    /// `<dir>#<host>`, as `nixos-rebuild --flake` takes it
    fn rebuild_ref(&self) -> String {
        format!("{}#{}", self.dir.display(), self.host)
    }

    /// `<dir>#nixosConfigurations.<host>`, as `nix eval` takes it
    fn system_ref(&self) -> String {
        format!("{}#nixosConfigurations.{}", self.dir.display(), self.host)
    }

    fn load_packages(&self) -> Result<ManagedPackages> {
        let path = self.packages_path();
        let contents = fs::read_to_string(&path).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                PacMagicError::SetupRequired(format!(
                    "{} does not exist; run `pacmagic init-nixos` first",
                    path.display()
                ))
            } else {
                e.into()
            }
        })?;
        serde_json::from_str(&contents).map_err(|e| {
            PacMagicError::ConfigError(format!("Cannot parse {}: {}", path.display(), e))
        })
    }

    /// A flake only sees git-tracked files, so an untracked packages file or
    /// module would be silently ignored by the rebuild. Read-only: pacmagic
    /// never runs `git add` itself.
    fn check_tracked(&self, verbose: bool) -> Result<()> {
        if which::which("git").is_err() {
            return Ok(());
        }
        let probe = CommandExecutor::new(false, verbose);

        let mut cmd = Command::new("git");
        cmd.arg("-C")
            .arg(&self.dir)
            .args(["rev-parse", "--is-inside-work-tree"]);
        if probe.execute_capture_accepting(cmd, &[128])?.trim() != "true" {
            return Ok(()); // not a git flake: every file is visible
        }

        let mut cmd = Command::new("git");
        cmd.arg("-C")
            .arg(&self.dir)
            .args(["ls-files", "--", PACKAGES_FILE, MODULE_FILE]);
        let tracked = probe.execute_capture(cmd)?;
        let untracked: Vec<&str> = [PACKAGES_FILE, MODULE_FILE]
            .into_iter()
            .filter(|f| !tracked.lines().any(|l| l == *f))
            .collect();
        if untracked.is_empty() {
            return Ok(());
        }
        Err(PacMagicError::SetupRequired(format!(
            "The flake cannot see untracked files. Track them first:\n  git -C {} add {}",
            self.dir.display(),
            untracked.join(" ")
        )))
    }

    /// Evaluate the system configuration once: whether it imports the
    /// pacmagic module, and what each requested name resolves to
    fn evaluate(&self, names: &[&str], verbose: bool) -> Result<Evaluation> {
        let quoted: Vec<String> = names.iter().map(|n| format!("\"{}\"", n)).collect();
        let apply = format!(
            r#"sys: let
  lib = sys.pkgs.lib;
  declared = map (p: p.outPath) (sys.config.environment.systemPackages
    ++ lib.concatMap (u: u.packages) (lib.attrValues sys.config.users.users));
  describe = name: let
    found = builtins.tryEval (lib.attrByPath (lib.splitString "." name) null sys.pkgs);
    status =
      if !found.success then "unavailable"
      else if found.value == null then "missing"
      else if !(lib.isDerivation found.value) then "not-a-package"
      else if !(builtins.tryEval found.value.drvPath).success then "unavailable"
      else if builtins.elem found.value.outPath declared then "declared"
      else "ok";
  in
    {{ inherit status; }};
in {{
  imported = builtins.any (f: baseNameOf (toString f) == "{module}")
    sys.options.environment.systemPackages.files;
  packages = lib.genAttrs [ {names} ] describe;
}}"#,
            module = MODULE_FILE,
            names = quoted.join(" ")
        );

        log::info!(
            "Checking {} against {}",
            names.join(", "),
            self.system_ref()
        );
        let mut cmd = Command::new("nix");
        // Reading must never touch the lock: that is `update`'s job alone
        cmd.args(["eval", "--json", "--no-write-lock-file"])
            .arg(self.system_ref())
            .arg("--apply")
            .arg(apply);
        let output = CommandExecutor::new(false, verbose).execute_capture(cmd)?;
        Ok(serde_json::from_str(&output)?)
    }
}

impl Flake {
    fn not_imported(&self) -> PacMagicError {
        PacMagicError::SetupRequired(format!(
            "nixosConfigurations.{} does not import {}. Add ./{} to its imports \
             (e.g. `imports = [ ./{} ];` in configuration.nix)",
            self.host, MODULE_FILE, MODULE_FILE, MODULE_FILE
        ))
    }
}

/// What a name resolves to in the system's nixpkgs
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum Status {
    /// A package the configuration can install
    Ok,
    /// Such a package, already in the configuration outside pacmagic
    Declared,
    /// No such attribute
    Missing,
    /// An attribute set of packages, like `python3Packages`
    NotAPackage,
    /// Removed, broken, or unfree/insecure and not allowed
    Unavailable,
}

#[derive(Debug, Deserialize)]
struct PackageEvaluation {
    status: Status,
}

#[derive(Debug, Deserialize)]
struct Evaluation {
    imported: bool,
    packages: HashMap<String, PackageEvaluation>,
}

impl Evaluation {
    fn with_status<'a>(&self, names: &[&'a str], status: Status) -> Vec<&'a str> {
        names
            .iter()
            .copied()
            .filter(|n| self.packages.get(*n).map(|p| p.status) == Some(status))
            .collect()
    }
}

fn expand_tilde(path: &Path) -> PathBuf {
    match (path.strip_prefix("~"), dirs::home_dir()) {
        (Ok(rest), Some(home)) => home.join(rest),
        _ => path.to_path_buf(),
    }
}

/// Where a package is declared by hand in the flake's `.nix` files, as
/// `file:line` (at most five), so the user knows what to edit
fn find_declarations(dir: &Path, name: &str) -> Vec<String> {
    fn walk(dir: &Path, root: &Path, name: &str, found: &mut Vec<String>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        let mut entries: Vec<_> = entries.flatten().map(|e| e.path()).collect();
        entries.sort();
        for path in entries {
            if found.len() >= 5 {
                return;
            }
            let hidden = path
                .file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with('.'));
            // symlink_metadata: never follow `result` links into the store
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.is_dir() && !hidden {
                walk(&path, root, name, found);
            } else if meta.is_file() && path.extension().is_some_and(|e| e == "nix") {
                let Ok(contents) = fs::read_to_string(&path) else {
                    continue;
                };
                for (i, line) in contents.lines().enumerate() {
                    let code = line.split('#').next().unwrap_or("");
                    if contains_word(code, name) {
                        let rel = path.strip_prefix(root).unwrap_or(&path);
                        found.push(format!("{}:{}", rel.display(), i + 1));
                    }
                }
            }
        }
    }

    let mut found = Vec::new();
    walk(dir, dir, name, &mut found);
    found.truncate(5);
    found
}

/// Whether `word` occurs in `line` delimited by characters that cannot be part
/// of a Nix identifier
fn contains_word(line: &str, word: &str) -> bool {
    let is_ident = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '\'');
    line.match_indices(word).any(|(i, _)| {
        let before = line[..i].chars().next_back();
        let after = line[i + word.len()..].chars().next();
        !before.is_some_and(is_ident) && !after.is_some_and(is_ident)
    })
}

/// What `pacmagic init-nixos` created, for the caller to report
pub struct InitReport {
    pub flake: PathBuf,
    pub created: Vec<PathBuf>,
}

/// Write the empty packages file and the module that reads it into the system
/// flake. Never overwrites, never edits other files, never runs git.
/// The user `init` writes into the module: whoever ran pacmagic, through sudo
/// or not
pub fn current_user() -> Result<String> {
    std::env::var("SUDO_USER")
        .or_else(|_| std::env::var("USER"))
        .map_err(|_| {
            PacMagicError::ConfigError("Cannot tell the user name: $USER is not set".to_string())
        })
}

pub fn init(
    flake_dir: Option<&Path>,
    settings: &NixosSettings,
    user: &str,
    dry_run: bool,
) -> Result<InitReport> {
    let mut settings = settings.clone();
    if let Some(dir) = flake_dir {
        settings.flake = Some(dir.to_path_buf());
    }
    let flake = Flake::locate(&settings)?;

    let existing: Vec<String> = [flake.packages_path(), flake.module_path()]
        .iter()
        .filter(|p| p.exists())
        .map(|p| p.display().to_string())
        .collect();
    if !existing.is_empty() {
        return Err(PacMagicError::InvalidOperation(format!(
            "Already initialized, refusing to overwrite: {}",
            existing.join(", ")
        )));
    }

    if user.is_empty()
        || !user
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
    {
        return Err(PacMagicError::ConfigError(format!(
            "'{}' is not a user name pacmagic can write into Nix",
            user
        )));
    }

    let files = [
        (flake.packages_path(), ManagedPackages::default().to_json()?),
        (flake.module_path(), module_source(user)),
    ];
    for (path, contents) in &files {
        if dry_run {
            eprintln!("🔍 Would write {}", path.display());
        } else {
            fs::write(path, contents)?;
        }
    }

    Ok(InitReport {
        flake: flake.dir,
        created: files.into_iter().map(|(p, _)| p).collect(),
    })
}

fn module_source(user: &str) -> String {
    format!(
        r#"# Packages installed with pacmagic. The list itself is {packages}, which
# pacmagic edits; this file was written once by `pacmagic init-nixos` and is
# never rewritten, so it is yours to change.
{{ lib, pkgs, ... }}:
let
  packages = builtins.fromJSON (builtins.readFile ./{packages});
  resolve = name: lib.getAttrFromPath (lib.splitString "." name) pkgs;
in
{{
  users.users."{user}".packages = map resolve (packages.user or [ ]);
  environment.systemPackages = map resolve (packages.system or [ ]);
}}
"#,
        packages = PACKAGES_FILE,
        user = user
    )
}

pub struct Nixos {
    /// A bad settings section is kept as its error, so it fails only the
    /// nixos operations, not the construction of every adapter
    settings: std::result::Result<NixosSettings, String>,
}

impl Nixos {
    pub fn new() -> Self {
        Self {
            settings: Ok(NixosSettings::default()),
        }
    }

    pub fn from_config(config: &PackageManagerConfig) -> Self {
        Self {
            settings: NixosSettings::from_config(config),
        }
    }

    fn settings(&self) -> Result<&NixosSettings> {
        self.settings
            .as_ref()
            .map_err(|e| PacMagicError::ConfigError(e.clone()))
    }

    fn flake(&self) -> Result<Flake> {
        Flake::locate(self.settings()?)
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

    /// Apply the configuration as the `apply` setting says
    fn rebuild(&self, flake: &Flake, options: &OperationOptions) -> Result<()> {
        let action = match self.settings()?.apply {
            Apply::Switch => "switch",
            Apply::Boot => "boot",
            Apply::None => {
                println!(
                    "Not rebuilding (apply = \"none\"). Apply with: nixos-rebuild switch --flake {} --sudo",
                    flake.rebuild_ref()
                );
                return Ok(());
            }
        };
        // Run as the user: `--sudo` elevates only activation, so evaluation and
        // the flake lock stay the user's
        let mut cmd = Command::new("nixos-rebuild");
        cmd.arg(action).arg("--flake").arg(flake.rebuild_ref());
        if options.use_sudo {
            cmd.arg("--sudo");
        }
        cmd.args(&options.extra_flags);
        Self::executor(options).execute_interactive(cmd)
    }

    /// Write the new package list and rebuild; put the old list back if the
    /// rebuild fails, so the flake is not left in a state that does not build
    fn write_and_rebuild(
        &self,
        flake: &Flake,
        before: &ManagedPackages,
        after: &ManagedPackages,
        options: &OperationOptions,
    ) -> Result<()> {
        let difference = |from: &ManagedPackages, to: &ManagedPackages| -> Vec<String> {
            let user = from
                .user
                .difference(&to.user)
                .map(|n| format!("{} (user)", n));
            let system = from
                .system
                .difference(&to.system)
                .map(|n| format!("{} (system)", n));
            user.chain(system).collect()
        };
        let added = difference(after, before);
        let removed = difference(before, after);

        let path = flake.packages_path();
        if options.dry_run {
            if !added.is_empty() {
                eprintln!("🔍 Would add to {}: {}", path.display(), added.join(", "));
            }
            if !removed.is_empty() {
                eprintln!(
                    "🔍 Would remove from {}: {}",
                    path.display(),
                    removed.join(", ")
                );
            }
            return self.rebuild(flake, options);
        }

        let previous = fs::read_to_string(&path)?;
        fs::write(&path, after.to_json()?)?;
        if let Err(e) = self.rebuild(flake, options) {
            fs::write(&path, previous)?;
            eprintln!(
                "Rebuild failed; {} is back to how it was. If the failure came during \
                 activation, the new generation may already be current: rebuild again to match.",
                path.display()
            );
            return Err(e);
        }
        Ok(())
    }
}

impl Default for Nixos {
    fn default() -> Self {
        Self::new()
    }
}

impl PackageManager for Nixos {
    fn name(&self) -> &str {
        "nixos"
    }

    fn command_names(&self) -> &[&str] {
        &["nixos-rebuild"]
    }

    fn is_available(&self) -> bool {
        Path::new("/etc/NIXOS").exists() && which::which("nixos-rebuild").is_ok()
    }

    fn priority(&self) -> u8 {
        90
    }

    fn supports_operation(&self, operation: Operation) -> bool {
        matches!(
            operation,
            Operation::Install
                | Operation::Remove
                | Operation::Update
                | Operation::UpgradeAll
                | Operation::List
        )
    }

    fn install(&self, packages: &[&str], options: &OperationOptions) -> Result<()> {
        for package in packages {
            validate_attr_path(package)?;
        }
        let settings = self.settings()?;
        let flake = self.flake()?;
        let before = flake.load_packages()?;
        flake.check_tracked(options.verbose)?;

        let mut requested: Vec<&str> = Vec::new();
        let mut managed: Vec<&str> = Vec::new();
        for &package in packages {
            if before.contains(package) {
                managed.push(package);
            } else if !requested.contains(&package) {
                requested.push(package);
            }
        }
        if !managed.is_empty() {
            if options.install_behavior == InstallBehavior::Abort {
                return Err(PacMagicError::ExecutionError(format!(
                    "Package(s) already installed: {}",
                    managed.join(", ")
                )));
            }
            // Versions follow the flake lock, so upgrade/reinstall mean nothing
            // for a single package: already installed is simply skipped
            log::info!("Already installed: {}", managed.join(", "));
        }
        if requested.is_empty() {
            return Ok(());
        }

        let evaluation = flake.evaluate(&requested, options.verbose)?;
        if !evaluation.imported {
            return Err(flake.not_imported());
        }

        let missing = evaluation.with_status(&requested, Status::Missing);
        if !missing.is_empty() {
            return Err(PacMagicError::PackageNotFound(missing.join(", ")));
        }
        let not_packages = evaluation.with_status(&requested, Status::NotAPackage);
        if !not_packages.is_empty() {
            return Err(PacMagicError::InvalidOperation(format!(
                "Not packages but package sets: {} (name one package inside, like python3Packages.requests)",
                not_packages.join(", ")
            )));
        }
        let unavailable = evaluation.with_status(&requested, Status::Unavailable);
        if !unavailable.is_empty() {
            return Err(PacMagicError::ExecutionError(format!(
                "Cannot be installed with the current configuration (removed, broken, or unfree/insecure \
                 and not allowed): {}. Run `nix eval {}.pkgs.{}.drvPath` to see why",
                unavailable.join(", "),
                flake.system_ref(),
                unavailable[0]
            )));
        }
        let declared = evaluation.with_status(&requested, Status::Declared);
        if !declared.is_empty() {
            if options.install_behavior == InstallBehavior::Abort {
                return Err(PacMagicError::ExecutionError(format!(
                    "Package(s) already installed outside pacmagic: {}",
                    declared.join(", ")
                )));
            }
            log::info!(
                "Already installed outside pacmagic, skipping: {}",
                declared.join(", ")
            );
        }

        let mut after = before.clone();
        for package in evaluation.with_status(&requested, Status::Ok) {
            after.insert(settings.scope, package);
        }
        if after == before {
            return Ok(());
        }
        self.write_and_rebuild(&flake, &before, &after, options)
    }

    fn remove(&self, packages: &[&str], options: &OperationOptions) -> Result<()> {
        for package in packages {
            validate_attr_path(package)?;
        }
        let flake = self.flake()?;
        let before = flake.load_packages()?;
        flake.check_tracked(options.verbose)?;

        let mut after = before.clone();
        let mut unmanaged = Vec::new();
        for &package in packages {
            if !after.remove(package) && !before.contains(package) {
                unmanaged.push(package);
            }
        }
        if !unmanaged.is_empty() {
            let details: Vec<String> = unmanaged
                .iter()
                .map(|p| {
                    let last = p.rsplit('.').next().unwrap_or(p);
                    match find_declarations(&flake.dir, last).as_slice() {
                        [] => p.to_string(),
                        found => format!("{}: remove it by hand, maybe at {}", p, found.join(", ")),
                    }
                })
                .collect();
            return Err(PacMagicError::NotManaged(details.join("\n")));
        }

        self.write_and_rebuild(&flake, &before, &after, options)
    }

    fn update(&self, options: &OperationOptions) -> Result<()> {
        let settings = self.settings()?;
        let flake = self.flake()?;
        let mut cmd = Command::new("nix");
        cmd.args(["flake", "update"])
            .args(&settings.update_inputs)
            .arg("--flake")
            .arg(&flake.dir);
        Self::executor(options).execute_interactive(cmd)
    }

    fn upgrade(&self, _packages: &[&str], _options: &OperationOptions) -> Result<()> {
        Err(self.unsupported(Operation::Upgrade))
    }

    fn upgrade_all(&self, options: &OperationOptions) -> Result<()> {
        self.update(options)?;
        let flake = self.flake()?;
        self.rebuild(&flake, options)
    }

    fn search(&self, _query: &str, _options: &OperationOptions) -> Result<Vec<Package>> {
        Err(self.unsupported(Operation::Search))
    }

    fn list_installed(&self, _options: &OperationOptions) -> Result<Vec<Package>> {
        // Only reads the JSON, so it stays fast enough for shell completion
        let packages = self.flake()?.load_packages()?;
        Ok(packages
            .iter()
            .map(|(scope, name)| {
                let mut pkg =
                    Package::new(name.clone(), self.name().to_string()).with_installed(true);
                pkg.repository = Some(scope.to_string());
                pkg
            })
            .collect())
    }

    fn info(&self, _packages: &[&str], _options: &OperationOptions) -> Result<()> {
        Err(self.unsupported(Operation::Info))
    }

    fn clean(&self, _options: &OperationOptions) -> Result<()> {
        Err(self.unsupported(Operation::Clean))
    }

    fn files(&self, _package: &str, _options: &OperationOptions) -> Result<Vec<String>> {
        Err(self.unsupported(Operation::Files))
    }

    fn check(&self, _options: &OperationOptions) -> Result<()> {
        Err(self.unsupported(Operation::Check))
    }

    fn autoremove(&self, _options: &OperationOptions) -> Result<()> {
        Err(self.unsupported(Operation::Autoremove))
    }

    fn owns(&self, _file_or_command: &str, _options: &OperationOptions) -> Result<String> {
        Err(self.unsupported(Operation::Owns))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings_from(toml_src: &str) -> std::result::Result<NixosSettings, String> {
        let config: PackageManagerConfig = toml::from_str(toml_src).unwrap();
        NixosSettings::from_config(&config)
    }

    #[test]
    fn test_settings_defaults() {
        let settings = settings_from("").unwrap();
        assert_eq!(settings, NixosSettings::default());
        assert_eq!(settings.scope, Scope::User);
        assert_eq!(settings.apply, Apply::Switch);
        assert_eq!(settings.update_inputs, vec!["nixpkgs"]);
    }

    #[test]
    fn test_settings_parse() {
        let settings = settings_from(
            r#"
            enabled = true
            flake = "/home/me/nixos"
            host = "box"
            scope = "system"
            apply = "none"
            update_inputs = ["nixpkgs", "zen-browser"]
            "#,
        )
        .unwrap();
        assert_eq!(settings.flake, Some(PathBuf::from("/home/me/nixos")));
        assert_eq!(settings.host.as_deref(), Some("box"));
        assert_eq!(settings.scope, Scope::System);
        assert_eq!(settings.apply, Apply::None);
        assert_eq!(settings.update_inputs, vec!["nixpkgs", "zen-browser"]);
    }

    #[test]
    fn test_settings_reject_typos_and_bad_values() {
        assert!(settings_from("scop = \"user\"").is_err());
        assert!(settings_from("scope = \"everyone\"").is_err());
    }

    #[test]
    fn test_settings_reject_update_inputs_that_would_move_everything_or_be_flags() {
        assert!(settings_from("update_inputs = []").is_err());
        assert!(settings_from("update_inputs = [\"--commit-lock-file\"]").is_err());
        assert!(settings_from("update_inputs = [\"\"]").is_err());
    }

    #[test]
    fn test_module_quotes_the_user_name() {
        assert!(module_source("john.doe").contains("users.users.\"john.doe\".packages"));
    }

    #[test]
    fn test_bad_settings_fail_only_nixos_operations() {
        let config: PackageManagerConfig = toml::from_str("apply = \"maybe\"").unwrap();
        let nixos = Nixos::from_config(&config);
        assert_eq!(nixos.name(), "nixos");
        assert!(matches!(
            nixos.list_installed(&OperationOptions::default()),
            Err(PacMagicError::ConfigError(_))
        ));
    }

    #[test]
    fn test_validate_attr_path() {
        for ok in [
            "ripgrep",
            "python3Packages.requests",
            "_1password-gui",
            "gtk+3",
            "0ad",
        ] {
            assert!(validate_attr_path(ok).is_ok(), "{ok}");
        }
        for bad in [
            "", "-flag", "a..b", ".a", "a.", "a\"b", "a$b", "a\\b", "a b", "a/b", "a:b", "a*",
        ] {
            assert!(validate_attr_path(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn test_managed_packages_round_trip_sorted() {
        let mut packages = ManagedPackages::default();
        packages.insert(Scope::User, "zoxide");
        packages.insert(Scope::User, "bat");
        packages.insert(Scope::User, "bat");
        packages.insert(Scope::System, "htop");
        let json = packages.to_json().unwrap();
        assert_eq!(
            json,
            "{\n  \"user\": [\n    \"bat\",\n    \"zoxide\"\n  ],\n  \"system\": [\n    \"htop\"\n  ]\n}\n"
        );
        assert_eq!(
            serde_json::from_str::<ManagedPackages>(&json).unwrap(),
            packages
        );
    }

    #[test]
    fn test_managed_packages_missing_lists_default_to_empty() {
        let packages: ManagedPackages = serde_json::from_str("{}").unwrap();
        assert_eq!(packages, ManagedPackages::default());
    }

    #[test]
    fn test_managed_packages_remove_from_either_scope() {
        let mut packages = ManagedPackages::default();
        packages.insert(Scope::User, "bat");
        packages.insert(Scope::System, "htop");
        assert!(packages.remove("htop"));
        assert!(packages.remove("bat"));
        assert!(!packages.remove("bat"));
        assert_eq!(packages, ManagedPackages::default());
    }

    #[test]
    fn test_contains_word() {
        assert!(contains_word("      ripgrep", "ripgrep"));
        assert!(contains_word("[ mpv ripgrep ]", "mpv"));
        assert!(contains_word("pkgs.mpv", "mpv"));
        assert!(!contains_word("mpvpaper", "mpv"));
        assert!(!contains_word("jellyfin-mpv-shim", "mpv"));
        assert!(!contains_word("libmpv", "mpv"));
    }

    #[test]
    fn test_find_declarations_skips_comments_hidden_dirs_and_other_files() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("configuration.nix"),
            "{\n  # mpv is great\n  packages = [ mpv ];\n}\n",
        )
        .unwrap();
        fs::create_dir(dir.path().join(".git")).unwrap();
        fs::write(dir.path().join(".git").join("x.nix"), "mpv").unwrap();
        fs::write(dir.path().join("README.md"), "mpv").unwrap();
        assert_eq!(
            find_declarations(dir.path(), "mpv"),
            vec!["configuration.nix:3"]
        );
    }

    #[test]
    fn test_locate_configured_flake() {
        let dir = tempfile::tempdir().unwrap();
        let settings = NixosSettings {
            flake: Some(dir.path().to_path_buf()),
            host: Some("box".to_string()),
            ..NixosSettings::default()
        };
        assert!(matches!(
            Flake::locate(&settings),
            Err(PacMagicError::ConfigError(_))
        ));

        fs::write(dir.path().join("flake.nix"), "{}").unwrap();
        let flake = Flake::locate(&settings).unwrap();
        let dir = fs::canonicalize(dir.path()).unwrap();
        assert_eq!(flake.dir, dir);
        assert_eq!(flake.rebuild_ref(), format!("{}#box", dir.display()));
        assert_eq!(
            flake.system_ref(),
            format!("{}#nixosConfigurations.box", dir.display())
        );
    }

    #[test]
    fn test_locate_rejects_unusable_host() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("flake.nix"), "{}").unwrap();
        let settings = NixosSettings {
            flake: Some(dir.path().to_path_buf()),
            host: Some("a.b".to_string()),
            ..NixosSettings::default()
        };
        assert!(Flake::locate(&settings).is_err());
    }

    #[test]
    fn test_init_writes_files_once() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("flake.nix"), "{}").unwrap();
        let settings = NixosSettings {
            host: Some("box".to_string()),
            ..NixosSettings::default()
        };

        // The name goes into Nix source, so nothing that could break out of it
        assert!(init(Some(dir.path()), &settings, "a\"; b", true).is_err());
        let report = init(Some(dir.path()), &settings, "alice", true).unwrap();
        assert_eq!(report.created.len(), 2);
        assert!(!dir.path().join(PACKAGES_FILE).exists(), "dry run wrote");

        init(Some(dir.path()), &settings, "alice", false).unwrap();
        let packages = fs::read_to_string(dir.path().join(PACKAGES_FILE)).unwrap();
        assert_eq!(
            serde_json::from_str::<ManagedPackages>(&packages).unwrap(),
            ManagedPackages::default()
        );
        let module = fs::read_to_string(dir.path().join(MODULE_FILE)).unwrap();
        assert!(module.contains("builtins.readFile ./pacmagic-packages.json"));
        assert!(module.contains("environment.systemPackages"));

        assert!(init(Some(dir.path()), &settings, "alice", false).is_err());
    }

    #[test]
    fn test_list_reads_the_packages_file() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("flake.nix"), "{}").unwrap();
        fs::write(
            dir.path().join(PACKAGES_FILE),
            r#"{"user": ["bat"], "system": ["htop"]}"#,
        )
        .unwrap();
        let nixos = Nixos {
            settings: Ok(NixosSettings {
                flake: Some(dir.path().to_path_buf()),
                host: Some("box".to_string()),
                ..NixosSettings::default()
            }),
        };
        let listed: Vec<(String, Option<String>)> = nixos
            .list_installed(&OperationOptions::default())
            .unwrap()
            .into_iter()
            .map(|p| (p.name, p.repository))
            .collect();
        assert_eq!(
            listed,
            vec![
                ("bat".to_string(), Some("user".to_string())),
                ("htop".to_string(), Some("system".to_string()))
            ]
        );
    }

    #[test]
    fn test_remove_unmanaged_package_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("flake.nix"), "{}").unwrap();
        fs::write(dir.path().join(PACKAGES_FILE), "{}").unwrap();
        fs::write(dir.path().join("configuration.nix"), "[\n  mpv\n]\n").unwrap();
        let nixos = Nixos {
            settings: Ok(NixosSettings {
                flake: Some(dir.path().to_path_buf()),
                host: Some("box".to_string()),
                ..NixosSettings::default()
            }),
        };
        match nixos.remove(&["mpv"], &OperationOptions::default().with_dry_run(true)) {
            Err(PacMagicError::NotManaged(msg)) => assert!(msg.contains("configuration.nix:2")),
            other => panic!("unexpected {:?}", other.err()),
        }
    }

    #[test]
    fn test_remove_dry_run_leaves_file_alone() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("flake.nix"), "{}").unwrap();
        let original = "{\"user\": [\"bat\"]}";
        fs::write(dir.path().join(PACKAGES_FILE), original).unwrap();
        let nixos = Nixos {
            settings: Ok(NixosSettings {
                flake: Some(dir.path().to_path_buf()),
                host: Some("box".to_string()),
                ..NixosSettings::default()
            }),
        };
        nixos
            .remove(
                &["bat"],
                &OperationOptions::default()
                    .with_dry_run(true)
                    .with_show_commands(false),
            )
            .unwrap();
        assert_eq!(
            fs::read_to_string(dir.path().join(PACKAGES_FILE)).unwrap(),
            original
        );
    }
}
