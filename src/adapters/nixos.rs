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
    PackageManager, Result, UpgradeGap,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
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

/// Whether `install` may allow unfree packages the configuration does not
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Unfree {
    /// Only with `install --unfree`
    #[default]
    Flag,
    /// Always, as if every install had `--unfree`
    Allow,
    /// Never, even with `--unfree`
    Deny,
    /// Ask on each install that needs it (`--unfree` or `--yes` answer yes)
    Ask,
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

    /// Whether `install` may allow unfree packages
    #[serde(default)]
    pub unfree: Unfree,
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
            unfree: Unfree::default(),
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
    /// The packages installed with `--unfree`: attribute path to the unfree
    /// package names (`lib.getName`) it needs allowed, its own and those of
    /// unfree dependencies, as nixpkgs' `allowUnfreePackages` matches them
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub unfree: BTreeMap<String, BTreeSet<String>>,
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
        self.unfree.remove(name);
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
  safe = v: let r = builtins.tryEval v; in if r.success then r.value else null;
  # Newer nixpkgs nests alternatives: {{ licenses = [ ... ]; operator = "OR"; }}
  licenseName = l:
    if !(builtins.isAttrs l) then toString l
    else if l ? licenses then lib.concatStringsSep " ${{l.operator or "OR"}} " (map licenseName l.licenses)
    else l.spdxId or l.fullName or "unknown";
  details = p: let
    meta = p.meta or {{ }};
    homepage = meta.homepage or null;
  in {{
    version = safe (p.version or null);
    description = safe (meta.description or null);
    homepage = safe (if builtins.isList homepage then lib.findFirst (_: true) null homepage else homepage);
    license = safe (lib.concatStringsSep ", " (map licenseName (lib.toList (meta.license or [ ]))));
    # What allowUnfreePackages matches
    pname = safe (lib.getName p);
    # Null while unfree and not allowed: then the derivation refuses to evaluate
    out_path = safe p.outPath;
  }};
  describe = name: let
    found = builtins.tryEval (lib.attrByPath (lib.splitString "." name) null sys.pkgs);
    isPackage = found.success && lib.isDerivation found.value;
    unfree = isPackage && safe (found.value.meta.unfree or false) == true;
    status =
      if !found.success then "unavailable"
      else if found.value == null then "missing"
      else if !isPackage then "not-a-package"
      else if !(builtins.tryEval found.value.drvPath).success then
        (if unfree then "unfree" else "unavailable")
      else if builtins.elem found.value.outPath declared then "declared"
      else "ok";
  in
    {{ inherit status unfree; }}
    // lib.optionalAttrs (builtins.elem status [ "ok" "declared" "unfree" ]) (details found.value);
in {{
  imported = builtins.any (f: baseNameOf (toString f) == "{module}")
    sys.options.environment.systemPackages.files;
  # nixpkgs.config.allowUnfreePackages, which adds to the user's own unfree
  # settings, is NixOS 26.05 and later
  unfree_list_supported = sys.pkgs.config ? allowUnfreePackages;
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
    /// Evaluate `names`, failing unless the module is imported and every name
    /// is a package the configuration can install, or could once unfree
    /// packages are allowed ([`Status::Unfree`], left to the caller)
    fn evaluate_installable(&self, names: &[&str], verbose: bool) -> Result<Evaluation> {
        let evaluation = self.evaluate(names, verbose)?;
        if !evaluation.imported {
            return Err(self.not_imported());
        }
        let missing = evaluation.with_status(names, Status::Missing);
        if !missing.is_empty() {
            return Err(PacMagicError::PackageNotFound(missing.join(", ")));
        }
        let not_packages = evaluation.with_status(names, Status::NotAPackage);
        if !not_packages.is_empty() {
            return Err(PacMagicError::InvalidOperation(format!(
                "Not packages but package sets: {} (name one package inside, like python3Packages.requests)",
                not_packages.join(", ")
            )));
        }
        let unavailable = evaluation.with_status(names, Status::Unavailable);
        if !unavailable.is_empty() {
            return Err(PacMagicError::ExecutionError(format!(
                "Cannot be installed with the current configuration (removed, broken, or insecure \
                 and not allowed): {}. Run `nix eval {}.pkgs.{}.drvPath` to see why",
                unavailable.join(", "),
                self.system_ref(),
                unavailable[0]
            )));
        }
        Ok(evaluation)
    }

    fn refuse_unfree(names: &[&str], hint: &str) -> PacMagicError {
        PacMagicError::ExecutionError(format!(
            "Unfree, and your configuration does not allow it: {}. {}",
            names.join(", "),
            hint
        ))
    }

    /// Fail unless pacmagic can allow unfree packages here: nixpkgs must have
    /// `allowUnfreePackages`, and the module must set it
    fn check_unfree_support(&self, evaluation: &Evaluation) -> Result<()> {
        if !evaluation.unfree_list_supported {
            return Err(PacMagicError::SetupRequired(
                "--unfree needs nixpkgs.config.allowUnfreePackages, which is NixOS 26.05 and later. \
                 On older nixpkgs, allow the package in your own configuration instead"
                    .to_string(),
            ));
        }
        let module = fs::read_to_string(self.module_path())?;
        if !module_handles_unfree(&module) {
            return Err(PacMagicError::SetupRequired(format!(
                "{} predates --unfree. Run `pacmagic init-nixos` to update it",
                self.module_path().display()
            )));
        }
        Ok(())
    }

    /// The unfree package names each of `names` needs allowed to build: its
    /// own and its unfree dependencies', except those the configuration
    /// already allows. Evaluates the configuration again with every unfree
    /// package allowed, tracing each that nixpkgs asks about
    fn unfree_needed(
        &self,
        names: &[&str],
        verbose: bool,
    ) -> Result<BTreeMap<String, BTreeSet<String>>> {
        const MARK: &str = "pacmagic-unfree:";
        let mut needed = BTreeMap::new();
        // One evaluation per package: traces do not say which package asked
        for &name in names {
            let apply = format!(
                r#"sys: let
  lib = sys.pkgs.lib;
  # nixpkgs asks the predicate only about unfree packages its lists do not allow
  own = sys.config.nixpkgs.config.allowUnfreePredicate or null;
  probe = sys.extendModules {{
    modules = [ {{
      # Last, so it wins over the configuration's own predicate, which it calls
      nixpkgs.config = lib.mkAfter {{
        allowUnfreePredicate = pkg:
          (builtins.isFunction own && own pkg)
          || builtins.trace "{mark}${{lib.getName pkg}}" true;
      }};
    }} ];
  }};
in (builtins.tryEval (lib.getAttrFromPath (lib.splitString "." "{name}") probe.pkgs).drvPath).success"#,
                mark = MARK,
                name = name
            );
            let mut cmd = Command::new("nix");
            cmd.args(["eval", "--json", "--no-write-lock-file"])
                .arg(self.system_ref())
                .arg("--apply")
                .arg(apply);
            let output = CommandExecutor::new(false, verbose).execute(cmd)?;
            if !serde_json::from_slice::<bool>(&output.stdout)? {
                return Err(PacMagicError::ExecutionError(format!(
                    "{} cannot be installed even with unfree packages allowed (broken or insecure?). \
                     Run `nix eval {}.pkgs.{}.drvPath` to see why",
                    name,
                    self.system_ref(),
                    name
                )));
            }
            let names: BTreeSet<String> = String::from_utf8_lossy(&output.stderr)
                .lines()
                .filter_map(|l| l.split_once(MARK).map(|(_, n)| n.trim().to_string()))
                .filter(|n| !n.is_empty())
                .collect();
            needed.insert(name.to_string(), names);
        }
        Ok(needed)
    }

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
    /// Unfree, and not allowed by the configuration
    Unfree,
    /// Removed, broken, or insecure and not allowed
    Unavailable,
}

#[derive(Debug, Deserialize)]
struct PackageEvaluation {
    status: Status,
    /// Under an unfree license, allowed or not
    unfree: bool,
    /// The package name, which nixpkgs' unfree settings match
    pname: Option<String>,
    version: Option<String>,
    description: Option<String>,
    homepage: Option<String>,
    license: Option<String>,
    /// What a hand declaration of the same package evaluates to
    out_path: Option<String>,
}

impl Flake {
    /// The packages the configuration's own files declare by hand (not
    /// NixOS's defaults, not pacmagic's list), with the file declaring each
    fn declared_by_hand(&self, verbose: bool) -> Result<Vec<HandDeclared>> {
        // The definitions of the two package options, kept to those from files
        // in this flake: the pacmagic module's own definition locates it
        let apply = format!(
            r#"sys: let
  lib = sys.pkgs.lib;
  unwrap = v:
    if builtins.isAttrs v && v ? _type then
      if v._type == "if" then (if v.condition then unwrap v.content else [ ])
      else if v._type == "merge" then lib.concatMap unwrap v.contents
      else if v._type == "order" || v._type == "override" then unwrap v.content
      else [ ]
    else [ v ];
  packagesOf = v: lib.concatMap unwrap (lib.concatMap lib.toList (unwrap v));
  module = lib.findFirst (d: baseNameOf d.file == "{module}") null
    sys.options.environment.systemPackages.definitionsWithLocations;
  # The flake's copy in the store, wherever in it the module is
  root = lib.concatStringsSep "/" (lib.take 4 (lib.splitString "/" module.file));
  own = d: lib.hasPrefix "${{root}}/" d.file && d.file != module.file;
  systemDefs = map (d: {{ inherit (d) file; scope = "system"; packages = packagesOf d.value; }})
    (builtins.filter own sys.options.environment.systemPackages.definitionsWithLocations);
  userDefs = lib.concatMap (d:
      lib.concatMap (u: lib.optional (u ? packages) {{ inherit (d) file; scope = "user"; packages = packagesOf u.packages; }})
        (lib.concatMap (users: lib.concatMap unwrap (lib.attrValues users)) (unwrap d.value)))
    (builtins.filter own sys.options.users.users.definitionsWithLocations);
  describe = d: p: let
    out = builtins.tryEval p.outPath;
  in {{
    inherit (d) scope;
    file = lib.removePrefix "${{root}}/" d.file;
    name = p.pname or (builtins.parseDrvName p.name).name;
    version = p.version or "";
    out_path = if out.success then out.value else null;
  }};
in
  if module == null then null
  else lib.concatMap (d: map (describe d) d.packages) (systemDefs ++ userDefs)"#,
            module = MODULE_FILE
        );

        let mut cmd = Command::new("nix");
        cmd.args(["eval", "--json", "--no-write-lock-file"])
            .arg(self.system_ref())
            .arg("--apply")
            .arg(apply);
        let output = CommandExecutor::new(false, verbose).execute_capture(cmd)?;
        let declared: Option<Vec<HandDeclared>> = serde_json::from_str(&output)?;
        let mut declared = declared.ok_or_else(|| self.not_imported())?;
        declared.sort_by(|a, b| (&a.name, &a.file).cmp(&(&b.name, &b.file)));
        declared.dedup();
        Ok(declared)
    }
}

/// A package the configuration declares outside pacmagic
#[derive(Debug, PartialEq, Eq, Deserialize)]
struct HandDeclared {
    /// The package's name (`pname`), not necessarily its attribute path
    name: String,
    version: String,
    /// Relative to the flake root
    file: String,
    /// The option declaring it: `users.users.<name>.packages` is user
    scope: Scope,
    out_path: Option<String>,
}

#[derive(Debug, Deserialize)]
struct Evaluation {
    imported: bool,
    unfree_list_supported: bool,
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

/// Whether this install allows unfree packages, as the `unfree` setting and
/// `--unfree` decide; an error if `blocked`, the packages that need it, cannot
/// be installed. With nothing blocked, only says whether to record unfree
/// packages the configuration already allows
fn unfree_allowed(policy: Unfree, options: &OperationOptions, blocked: &[&str]) -> Result<bool> {
    let refuse = |hint: &str| Err(Flake::refuse_unfree(blocked, hint));
    match policy {
        Unfree::Deny if options.allow_unfree => Err(PacMagicError::ExecutionError(
            "--unfree is turned off by unfree = \"deny\" under [package_managers.nixos]"
                .to_string(),
        )),
        Unfree::Deny if !blocked.is_empty() => {
            refuse("pacmagic does not allow them (unfree = \"deny\" in its config)")
        }
        Unfree::Deny => Ok(false),
        Unfree::Allow => Ok(true),
        _ if options.allow_unfree => Ok(true),
        _ if blocked.is_empty() => Ok(false),
        Unfree::Flag => refuse("To allow just these packages, install them with --unfree"),
        Unfree::Ask => {
            let question = format!(
                "Unfree, and your configuration does not allow it: {}. Allow just these packages?",
                blocked.join(", ")
            );
            if ask(&question, options)? {
                Ok(true)
            } else {
                refuse("Declined")
            }
        }
    }
}

/// Ask a yes/no question on the terminal; `--yes` answers yes, and a dry run no
fn ask(question: &str, options: &OperationOptions) -> Result<bool> {
    use std::io::Write;
    if options.no_confirm {
        return Ok(true);
    }
    if options.dry_run {
        println!("[dry run] Would ask: {} [y/N]", question);
        return Ok(false);
    }
    print!("{} [y/N]: ", question);
    std::io::stdout().flush()?;
    let mut input = String::new();
    std::io::stdin().read_line(&mut input)?;
    Ok(matches!(input.trim().to_lowercase().as_str(), "y" | "yes"))
}

/// `packages` split into those pacmagic already manages and the rest, each
/// once and in order
fn split_managed<'a>(
    managed: &ManagedPackages,
    packages: &[&'a str],
) -> (Vec<&'a str>, Vec<&'a str>) {
    let mut seen = BTreeSet::new();
    packages
        .iter()
        .copied()
        .filter(|p| seen.insert(*p))
        .partition(|p| managed.contains(p))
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
                found.extend(declarations_in_file(&path, root, name));
            }
        }
    }

    let mut found = Vec::new();
    walk(dir, dir, name, &mut found);
    found.truncate(5);
    found
}

/// The lines of one `.nix` file that mention `name` outside comments, as
/// `file:line` relative to `root`
fn declarations_in_file(path: &Path, root: &Path, name: &str) -> Vec<String> {
    let Ok(contents) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let rel = path.strip_prefix(root).unwrap_or(path);
    contents
        .lines()
        .enumerate()
        .filter(|(_, line)| contains_word(line.split('#').next().unwrap_or(""), name))
        .map(|(i, _)| format!("{}:{}", rel.display(), i + 1))
        .collect()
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

/// What `pacmagic init-nixos` did, for the caller to report
pub struct InitReport {
    pub flake: PathBuf,
    /// Files it created: they still need importing and `git add`
    pub created: Vec<PathBuf>,
    /// An unchanged module from an older pacmagic, rewritten to the current one
    pub updated: Vec<PathBuf>,
    /// A module changed by hand that lacks something pacmagic now needs: what
    /// to add to it, since pacmagic never rewrites it
    pub to_add_by_hand: Option<String>,
}

/// The user `init` writes into the module: whoever ran pacmagic, through sudo
/// or not
pub fn current_user() -> Result<String> {
    std::env::var("SUDO_USER")
        .or_else(|_| std::env::var("USER"))
        .map_err(|_| {
            PacMagicError::ConfigError("Cannot tell the user name: $USER is not set".to_string())
        })
}

/// Set up the system flake: write the empty packages file and the module that
/// reads it, whichever is missing. Run again, it brings a module pacmagic
/// wrote and nobody changed up to date, since an older module lacks what newer
/// pacmagic needs; a module changed by hand is never rewritten. Never edits
/// other files, never runs git.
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

    let mut writes = Vec::new();
    let mut created = Vec::new();
    let mut updated = Vec::new();
    let mut to_add_by_hand = None;

    let packages_path = flake.packages_path();
    if !packages_path.exists() {
        writes.push((packages_path.clone(), ManagedPackages::default().to_json()?));
        created.push(packages_path);
    }

    let module_path = flake.module_path();
    match fs::read_to_string(&module_path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            check_user_name(user)?;
            writes.push((module_path.clone(), module_source(user)));
            created.push(module_path);
        }
        Err(e) => return Err(e.into()),
        Ok(module) => match module_user(&module) {
            // Written for the user it names: keep that user, not whoever runs this
            Some(owner) if module == module_source(owner) => {}
            Some(owner) if module == module_source_v1(owner) => {
                writes.push((module_path.clone(), module_source(owner)));
                updated.push(module_path);
            }
            _ if module_handles_unfree(&module) => {}
            _ => to_add_by_hand = Some(UNFREE_SNIPPET.to_string()),
        },
    }

    for (path, contents) in &writes {
        if dry_run {
            eprintln!("🔍 Would write {}", path.display());
        } else {
            fs::write(path, contents)?;
        }
    }

    Ok(InitReport {
        flake: flake.dir,
        created,
        updated,
        to_add_by_hand,
    })
}

fn check_user_name(user: &str) -> Result<()> {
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
    Ok(())
}

/// The user a module pacmagic wrote installs packages for
fn module_user(module: &str) -> Option<&str> {
    let (_, rest) = module.split_once("users.users.\"")?;
    let (user, _) = rest.split_once('"')?;
    check_user_name(user).ok().map(|_| user)
}

/// Whether a module, maybe changed by hand, passes `--unfree` packages to nixpkgs
fn module_handles_unfree(module: &str) -> bool {
    module.contains("packages.unfree")
}

/// What a module changed by hand needs for `--unfree`, inside its `{ ... }`
const UNFREE_SNIPPET: &str = r#"  nixpkgs.config = lib.mkIf ((packages.unfree or { }) != { }) {
    allowUnfreePackages = lib.unique (lib.concatLists (lib.attrValues packages.unfree));
  };"#;

/// The module `init` writes. Never change a released version in place: `init`
/// recognises an unchanged module by comparing it with each version, so add a
/// new one and keep the old as `module_source_vN` for that comparison
fn module_source(user: &str) -> String {
    format!(
        r#"# Packages installed with pacmagic. The list itself is {packages}, which
# pacmagic edits. `pacmagic init-nixos` wrote this file, and updates it while it
# is exactly as written; once you change it, it is yours and never rewritten.
{{ lib, pkgs, ... }}:
let
  packages = builtins.fromJSON (builtins.readFile ./{packages});
  resolve = name: lib.getAttrFromPath (lib.splitString "." name) pkgs;
in
{{
  users.users."{user}".packages = map resolve (packages.user or [ ]);
  environment.systemPackages = map resolve (packages.system or [ ]);
  # Unfree packages installed with --unfree and their unfree dependencies, by
  # package name. Adds to your own unfree settings: allowUnfreePackages lists
  # merge, and allowUnfreePredicate allows what either allows. Only set when
  # there is one, since a read-only pkgs refuses any nixpkgs.config
{snippet}
}}
"#,
        packages = PACKAGES_FILE,
        user = user,
        snippet = UNFREE_SNIPPET
    )
}

/// The module from before `--unfree`
fn module_source_v1(user: &str) -> String {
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

/// The root flake's direct inputs that `update` does not move, each with how
/// long ago it last moved, read from the text of `flake.lock`
fn unmoved_inputs(lock: &str, update_inputs: &[String], now: u64) -> Result<Vec<UpgradeGap>> {
    let lock: serde_json::Value = serde_json::from_str(lock)?;
    let nodes = &lock["nodes"];
    let root = lock["root"].as_str().unwrap_or("root");
    let Some(inputs) = nodes[root]["inputs"].as_object() else {
        return Ok(Vec::new());
    };
    let mut gaps: Vec<UpgradeGap> = inputs
        .iter()
        .filter(|(name, _)| !update_inputs.contains(name))
        // An array is a `follows`: that input moves with the one it follows
        .filter_map(|(name, node)| Some((name, node.as_str()?)))
        .map(|(name, node)| {
            let reason = match nodes[node]["locked"]["lastModified"].as_u64() {
                Some(t) => format!(
                    "flake input not in update_inputs, last moved {} days ago",
                    now.saturating_sub(t) / 86_400
                ),
                None => "flake input not in update_inputs".to_string(),
            };
            UpgradeGap::new(name.clone(), reason)
        })
        .collect();
    gaps.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(gaps)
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
        // Not Upgrade: a single package's version follows the flake lock
        operation != Operation::Upgrade
    }

    fn install(&self, packages: &[&str], options: &OperationOptions) -> Result<()> {
        for package in packages {
            validate_attr_path(package)?;
        }
        let settings = self.settings()?;
        let flake = self.flake()?;
        let before = flake.load_packages()?;
        flake.check_tracked(options.verbose)?;

        let (managed, requested) = split_managed(&before, packages);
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

        let evaluation = flake.evaluate_installable(&requested, options.verbose)?;
        let allow_unfree = unfree_allowed(
            settings.unfree,
            options,
            &evaluation.with_status(&requested, Status::Unfree),
        )?;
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
        let mut unfree = Vec::new();
        let mut free = Vec::new();
        for package in requested {
            let Some(evaluated) = evaluation.packages.get(package) else {
                continue;
            };
            if !matches!(evaluated.status, Status::Ok | Status::Unfree) {
                continue;
            }
            after.insert(settings.scope, package);
            if !allow_unfree {
                continue;
            }
            if evaluated.unfree {
                unfree.push(package);
            } else {
                free.push(package);
            }
        }
        if !free.is_empty() && options.allow_unfree {
            log::info!(
                "Not unfree, so --unfree changes nothing for: {}",
                free.join(", ")
            );
        }
        if !unfree.is_empty() {
            flake.check_unfree_support(&evaluation)?;
            for (package, mut names) in flake.unfree_needed(&unfree, options.verbose)? {
                // Its own name even when the configuration already allows it,
                // so it stays installable if that setting goes
                if let Some(pname) = &evaluation.packages[&package].pname {
                    names.insert(pname.clone());
                }
                after.unfree.insert(package, names);
            }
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

    fn upgrade_gaps(&self, _options: &OperationOptions) -> Result<Vec<UpgradeGap>> {
        let settings = self.settings()?;
        let lock = fs::read_to_string(self.flake()?.dir.join("flake.lock"))?;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        unmoved_inputs(&lock, &settings.update_inputs, now)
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
        let flake = self.flake()?;
        log::info!(
            "Searching the nixpkgs your flake pins; the first search evaluates all of it and can take a minute"
        );
        // --inputs-from: the flake's locked nixpkgs, not whatever the registry points at
        let mut cmd = Command::new("nix");
        cmd.args(["search", "--json", "--no-write-lock-file", "--inputs-from"])
            .arg(&flake.dir)
            .arg("nixpkgs")
            .args(&terms);
        let output = Self::executor(options).execute_capture(cmd)?;
        if options.dry_run {
            return Ok(Vec::new());
        }
        search_results(&output, self.name())
    }

    fn list_installed(&self, options: &OperationOptions) -> Result<Vec<Package>> {
        // Without --all this only reads the JSON, so it stays fast enough for
        // shell completion
        let flake = self.flake()?;
        let mut packages: Vec<Package> = flake
            .load_packages()?
            .iter()
            .map(|(scope, name)| {
                Package::new(name.clone(), self.name().to_string())
                    .with_installed(true)
                    .with_repository(format!("pacmagic, {}", scope))
            })
            .collect();
        if options.list_all {
            packages.extend(
                flake
                    .declared_by_hand(options.verbose)?
                    .into_iter()
                    .map(|d| {
                        let mut pkg = Package::new(d.name, self.name().to_string())
                            .with_installed(true)
                            .with_repository(d.file);
                        if !d.version.is_empty() {
                            pkg = pkg.with_version(d.version);
                        }
                        pkg
                    }),
            );
        }
        Ok(packages)
    }

    fn adopt(&self, packages: &[&str], options: &OperationOptions) -> Result<()> {
        for package in packages {
            validate_attr_path(package)?;
        }
        let settings = self.settings()?;
        let flake = self.flake()?;
        let before = flake.load_packages()?;
        flake.check_tracked(options.verbose)?;

        let (managed, requested) = split_managed(&before, packages);
        if !managed.is_empty() {
            log::info!("Already managed by pacmagic: {}", managed.join(", "));
        }
        if requested.is_empty() {
            return Ok(());
        }

        let evaluation = flake.evaluate_installable(&requested, options.verbose)?;
        // A package declared by hand that builds is allowed by hand already
        let unfree = evaluation.with_status(&requested, Status::Unfree);
        if !unfree.is_empty() {
            return Err(Flake::refuse_unfree(
                &unfree,
                "Allow it in your own configuration first",
            ));
        }
        let by_hand = flake.declared_by_hand(options.verbose)?;

        // Adopting takes over a declaration in the flake's own files, matched
        // by store path since a file names the package by any expression
        let mut after = before.clone();
        let mut files: Vec<(&str, BTreeSet<&str>)> = Vec::new();
        let mut not_declared = Vec::new();
        for &package in &requested {
            let out_path = evaluation
                .packages
                .get(package)
                .and_then(|p| p.out_path.as_deref());
            let declarations: Vec<&HandDeclared> = by_hand
                .iter()
                .filter(|d| out_path.is_some() && d.out_path.as_deref() == out_path)
                .collect();
            let Some(first) = declarations.first() else {
                not_declared.push(package);
                continue;
            };
            // Keep it where it was: declared for both, it goes where installs go
            let scope = if declarations.iter().any(|d| d.scope == settings.scope) {
                settings.scope
            } else {
                first.scope
            };
            after.insert(scope, package);
            files.push((
                package,
                declarations.iter().map(|d| d.file.as_str()).collect(),
            ));
        }
        if !not_declared.is_empty() {
            return Err(PacMagicError::InvalidOperation(format!(
                "Not declared in your configuration's own files, so there is nothing to adopt: {}",
                not_declared.join(", ")
            )));
        }
        self.write_and_rebuild(&flake, &before, &after, options)?;

        // pacmagic never edits hand-written Nix: point at the line instead.
        // Until it is deleted both places declare the package, which is harmless
        println!(
            "{} delete the old declarations by hand:",
            if options.dry_run {
                "Then"
            } else {
                "Adopted. Now"
            }
        );
        for (package, files) in files {
            let last = package.rsplit('.').next().unwrap_or(package);
            let lines: Vec<String> = files
                .iter()
                .flat_map(|f| declarations_in_file(&flake.dir.join(f), &flake.dir, last))
                .collect();
            let locations = if lines.is_empty() {
                files.into_iter().collect::<Vec<_>>()
            } else {
                lines.iter().map(String::as_str).collect()
            };
            println!("  {}: {}", package, locations.join(", "));
        }
        Ok(())
    }

    fn info(&self, packages: &[&str], options: &OperationOptions) -> Result<()> {
        for package in packages {
            validate_attr_path(package)?;
        }
        let flake = self.flake()?;
        let managed = match flake.load_packages() {
            Ok(managed) => managed,
            // Before init nothing is managed, but info still works
            Err(PacMagicError::SetupRequired(_)) => ManagedPackages::default(),
            Err(e) => return Err(e),
        };
        let evaluation = flake.evaluate(packages, options.verbose)?;

        let mut missing = Vec::new();
        let mut records = Vec::new();
        for &name in packages {
            let Some(package) = evaluation.packages.get(name) else {
                continue;
            };
            let installed = match package.status {
                Status::Missing => {
                    missing.push(name);
                    continue;
                }
                Status::NotAPackage => {
                    records.push(format!("{}: a package set, not a package", name));
                    continue;
                }
                Status::Unavailable => {
                    records.push(format!(
                        "{}: cannot be installed with the current configuration \
                         (removed, broken, or insecure and not allowed)",
                        name
                    ));
                    continue;
                }
                Status::Unfree => "no (unfree and not allowed: install with --unfree)",
                _ if managed.user.contains(name) => "yes, by pacmagic (user)",
                _ if managed.system.contains(name) => "yes, by pacmagic (system)",
                Status::Declared => "yes, declared outside pacmagic",
                Status::Ok => "no",
            };
            records.push(info_record(name, package, installed));
        }
        if !records.is_empty() {
            println!("{}", records.join("\n\n"));
        }

        if missing.is_empty() {
            Ok(())
        } else {
            Err(PacMagicError::PackageNotFound(missing.join(", ")))
        }
    }

    fn clean(&self, options: &OperationOptions) -> Result<()> {
        let mut cmd = Command::new("nix");
        cmd.args(["store", "gc"]).args(&options.extra_flags);
        Self::executor(options).execute_interactive(cmd)?;
        // Deliberately not nix-collect-garbage -d: deleting old generations
        // also deletes the ability to roll back to them
        println!(
            "Old generations still keep their packages. To delete them too, losing the \
             ability to roll back to them: sudo nix-collect-garbage -d"
        );
        Ok(())
    }

    fn files(&self, package: &str, options: &OperationOptions) -> Result<Vec<String>> {
        validate_attr_path(package)?;
        let flake = self.flake()?;
        let installable = format!("{}.pkgs.{}", flake.system_ref(), package);

        // The outputs installing it would add (`bin` but not `dev`, say)
        let mut cmd = Command::new("nix");
        cmd.args(["eval", "--json", "--no-write-lock-file"])
            .arg(&installable)
            .arg("--apply")
            .arg(
                "p: builtins.listToAttrs (map (o: { name = o; value = p.${o}.outPath; }) \
                 (p.meta.outputsToInstall or [ \"out\" ]))",
            );
        let outputs: BTreeMap<String, PathBuf> = serde_json::from_str(
            &CommandExecutor::new(false, options.verbose).execute_capture(cmd)?,
        )?;

        if outputs.values().any(|path| !path.exists()) {
            // Not in the store yet: fetch it (or build it) without installing it
            let names: Vec<&str> = outputs.keys().map(String::as_str).collect();
            let mut cmd = Command::new("nix");
            cmd.args(["build", "--no-link", "--no-write-lock-file"])
                .arg(format!("{}^{}", installable, names.join(",")));
            Self::executor(options).execute_interactive(cmd)?;
            if options.dry_run {
                return Ok(Vec::new());
            }
        }

        let mut files = Vec::new();
        for path in outputs.values() {
            list_files(path, &mut files);
        }
        files.sort();
        Ok(files)
    }

    fn check(&self, options: &OperationOptions) -> Result<()> {
        let flake = self.flake()?;
        let mut cmd = Command::new("nix");
        cmd.args(["flake", "check", "--no-build", "--no-write-lock-file"])
            .arg(&flake.dir)
            .args(&options.extra_flags);
        Self::executor(options).execute_interactive(cmd)
    }

    fn autoremove(&self, options: &OperationOptions) -> Result<()> {
        // Nothing is ever left orphaned in Nix: a dependency nothing refers to
        // is just a store path that garbage collection deletes
        println!("Nix has no orphaned dependencies; collecting unreferenced store paths instead.");
        self.clean(options)
    }

    fn owns(&self, file_or_command: &str, _options: &OperationOptions) -> Result<String> {
        let path = if file_or_command.contains('/') {
            PathBuf::from(file_or_command)
        } else {
            which::which(file_or_command).map_err(|_| {
                PacMagicError::PackageNotFound(format!("no command '{}' in PATH", file_or_command))
            })?
        };
        // Profiles are symlink farms: the real file is in its package's store path
        let real = fs::canonicalize(&path)?;
        store_package_name(&real).ok_or_else(|| {
            PacMagicError::PackageNotFound(format!("{} is not in the Nix store", real.display()))
        })
    }
}

#[derive(Debug, Deserialize)]
struct SearchHit {
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    version: Option<String>,
}

/// Turn `nix search --json` output into packages named by attribute path
fn search_results(json: &str, manager: &str) -> Result<Vec<Package>> {
    let hits: HashMap<String, SearchHit> = serde_json::from_str(json)?;
    let mut packages: Vec<Package> = hits
        .into_iter()
        .map(|(key, hit)| {
            // `legacyPackages.<system>.<attr path>`
            let name = key.splitn(3, '.').nth(2).unwrap_or(&key).to_string();
            let mut package = Package::new(name, manager.to_string());
            package.description = hit.description;
            package.version = hit.version;
            package
        })
        .collect();
    packages.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(packages)
}

/// The fields `info` prints for one package, skipping the ones nixpkgs leaves empty
fn info_record(name: &str, package: &PackageEvaluation, installed: &str) -> String {
    let fields = [
        ("Name", Some(name)),
        ("Version", package.version.as_deref()),
        ("Description", package.description.as_deref()),
        ("Homepage", package.homepage.as_deref()),
        ("License", package.license.as_deref()),
        ("Installed", Some(installed)),
    ];
    fields
        .iter()
        .filter_map(|(label, value)| {
            value
                .filter(|v| !v.is_empty())
                .map(|v| format!("{:<12}: {}", label, v))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The `name-version` part of the store path a file lives in
fn store_package_name(path: &Path) -> Option<String> {
    let entry = path.strip_prefix("/nix/store").ok()?.components().next()?;
    let (_hash, name) = entry.as_os_str().to_str()?.split_once('-')?;
    Some(name.to_string())
}

/// Every file and symlink under `path`, without following symlinks
fn list_files(path: &Path, files: &mut Vec<String>) {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return;
    };
    if meta.is_dir() {
        if let Ok(entries) = fs::read_dir(path) {
            for entry in entries.flatten() {
                list_files(&entry.path(), files);
            }
        }
    } else {
        files.push(path.display().to_string());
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
        assert_eq!(settings.unfree, Unfree::Flag);
    }

    #[test]
    fn test_unfree_policy() {
        let plain = OperationOptions::default();
        let flag = OperationOptions::default().with_allow_unfree(true);
        let yes = OperationOptions::default().with_no_confirm(true);
        let dry = OperationOptions::default().with_dry_run(true);
        let blocked = ["steam"];

        // flag: only --unfree allows
        assert!(unfree_allowed(Unfree::Flag, &plain, &blocked).is_err());
        assert!(!unfree_allowed(Unfree::Flag, &plain, &[]).unwrap());
        assert!(unfree_allowed(Unfree::Flag, &flag, &blocked).unwrap());
        // allow: always
        assert!(unfree_allowed(Unfree::Allow, &plain, &blocked).unwrap());
        // deny: never, and --unfree is an error even with nothing blocked
        assert!(unfree_allowed(Unfree::Deny, &plain, &blocked).is_err());
        assert!(!unfree_allowed(Unfree::Deny, &plain, &[]).unwrap());
        assert!(unfree_allowed(Unfree::Deny, &flag, &[]).is_err());
        // ask: --unfree and --yes answer yes, a dry run no, and nothing to ask is no
        assert!(unfree_allowed(Unfree::Ask, &flag, &blocked).unwrap());
        assert!(unfree_allowed(Unfree::Ask, &yes, &blocked).unwrap());
        assert!(unfree_allowed(Unfree::Ask, &dry, &blocked).is_err());
        assert!(!unfree_allowed(Unfree::Ask, &plain, &[]).unwrap());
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
            unfree = "ask"
            "#,
        )
        .unwrap();
        assert_eq!(settings.flake, Some(PathBuf::from("/home/me/nixos")));
        assert_eq!(settings.host.as_deref(), Some("box"));
        assert_eq!(settings.scope, Scope::System);
        assert_eq!(settings.apply, Apply::None);
        assert_eq!(settings.update_inputs, vec!["nixpkgs", "zen-browser"]);
        assert_eq!(settings.unfree, Unfree::Ask);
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
        assert_eq!(module_user(&module_source("john.doe")), Some("john.doe"));
        assert_eq!(module_user(&module_source_v1("alice")), Some("alice"));
        assert_eq!(module_user("{ }"), None);
    }

    #[test]
    fn test_module_handles_unfree() {
        assert!(module_handles_unfree(&module_source("alice")));
        assert!(!module_handles_unfree(&module_source_v1("alice")));
        assert!(module_source("alice").contains(UNFREE_SNIPPET));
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
    fn test_managed_packages_unfree_round_trip_and_removal() {
        let json = r#"{"user": ["steam"], "unfree": {"steam": ["steam", "steam-unwrapped"]}}"#;
        let mut packages: ManagedPackages = serde_json::from_str(json).unwrap();
        assert_eq!(
            packages.unfree["steam"],
            BTreeSet::from(["steam".to_string(), "steam-unwrapped".to_string()])
        );
        assert_eq!(
            serde_json::from_str::<ManagedPackages>(&packages.to_json().unwrap()).unwrap(),
            packages
        );
        // Removing the package stops allowing what it needed
        assert!(packages.remove("steam"));
        assert_eq!(packages, ManagedPackages::default());
    }

    #[test]
    fn test_evaluation_parses_unfree_status() {
        let evaluation: Evaluation = serde_json::from_str(
            r#"{"imported": true, "unfree_list_supported": true, "packages": {
                "steam": {"status": "unfree", "unfree": true, "pname": "steam", "out_path": null},
                "hello": {"status": "ok", "unfree": false, "pname": "hello", "out_path": "/nix/store/x-hello"}
            }}"#,
        )
        .unwrap();
        assert_eq!(
            evaluation.with_status(&["steam", "hello"], Status::Unfree),
            ["steam"]
        );
        assert!(!evaluation.packages["hello"].unfree);
    }

    #[test]
    fn test_operation_support() {
        let nixos = Nixos::new();
        for &op in Operation::all() {
            assert_eq!(
                nixos.supports_operation(op),
                op != Operation::Upgrade,
                "{op}"
            );
        }
    }

    #[test]
    fn test_info_record_skips_empty_fields() {
        let package = PackageEvaluation {
            status: Status::Ok,
            unfree: false,
            pname: None,
            version: Some("14.1.1".to_string()),
            description: Some(String::new()),
            homepage: None,
            license: Some("MIT".to_string()),
            out_path: None,
        };
        assert_eq!(
            info_record("ripgrep", &package, "no"),
            "Name        : ripgrep\nVersion     : 14.1.1\nLicense     : MIT\nInstalled   : no"
        );
    }

    #[test]
    fn test_search_results() {
        let json = r#"{
            "legacyPackages.x86_64-linux.ripgrep-all": {"description": "rga", "pname": "ripgrep-all", "version": "0.10.10"},
            "legacyPackages.x86_64-linux.python3Packages.requests": {"description": "HTTP", "pname": "requests", "version": "2.34.2"},
            "legacyPackages.x86_64-linux.ripgrep": {"description": "rg", "pname": "ripgrep", "version": "15.2.0"}
        }"#;
        let found: Vec<(String, Option<String>)> = search_results(json, "nixos")
            .unwrap()
            .into_iter()
            .map(|p| (p.name, p.version))
            .collect();
        assert_eq!(
            found,
            vec![
                (
                    "python3Packages.requests".to_string(),
                    Some("2.34.2".to_string())
                ),
                ("ripgrep".to_string(), Some("15.2.0".to_string())),
                ("ripgrep-all".to_string(), Some("0.10.10".to_string())),
            ]
        );
        assert!(search_results("{}", "nixos").unwrap().is_empty());
    }

    #[test]
    fn test_store_package_name() {
        assert_eq!(
            store_package_name(Path::new(
                "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-ripgrep-15.2.0/bin/rg"
            )),
            Some("ripgrep-15.2.0".to_string())
        );
        assert_eq!(store_package_name(Path::new("/usr/bin/rg")), None);
    }

    #[cfg(unix)]
    #[test]
    fn test_list_files_does_not_follow_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("bin")).unwrap();
        fs::write(dir.path().join("bin").join("tool"), "").unwrap();
        std::os::unix::fs::symlink("/", dir.path().join("root")).unwrap();
        let mut files = Vec::new();
        list_files(dir.path(), &mut files);
        files.sort();
        assert_eq!(
            files,
            vec![
                dir.path().join("bin").join("tool").display().to_string(),
                dir.path().join("root").display().to_string(),
            ]
        );
    }

    #[test]
    fn test_adopt_validates_before_touching_anything() {
        let nixos = Nixos::new();
        assert!(matches!(
            nixos.adopt(&["a\"b"], &OperationOptions::default()),
            Err(PacMagicError::InvalidOperation(_))
        ));
    }

    #[test]
    fn test_hand_declared_parses_null_as_not_imported() {
        let parsed: Option<Vec<HandDeclared>> = serde_json::from_str("null").unwrap();
        assert!(parsed.is_none());
        let parsed: Option<Vec<HandDeclared>> = serde_json::from_str(
            r#"[{"name": "mpv", "version": "0.42.0", "file": "configuration.nix",
                 "scope": "user", "out_path": "/nix/store/x-mpv-0.42.0"}]"#,
        )
        .unwrap();
        assert_eq!(
            parsed.unwrap(),
            vec![HandDeclared {
                name: "mpv".to_string(),
                version: "0.42.0".to_string(),
                file: "configuration.nix".to_string(),
                scope: Scope::User,
                out_path: Some("/nix/store/x-mpv-0.42.0".to_string()),
            }]
        );
    }

    #[test]
    fn test_split_managed_dedups_in_order() {
        let mut managed = ManagedPackages::default();
        managed.insert(Scope::User, "mpv");
        let (already, rest) = split_managed(&managed, &["vim", "mpv", "vim", "jq", "mpv"]);
        assert_eq!(already, vec!["mpv"]);
        assert_eq!(rest, vec!["vim", "jq"]);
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

        // Run again, it changes nothing, and never touches the package list
        fs::write(dir.path().join(PACKAGES_FILE), r#"{"user": ["bat"]}"#).unwrap();
        let report = init(Some(dir.path()), &settings, "bob", false).unwrap();
        assert!(report.created.is_empty() && report.updated.is_empty());
        assert!(report.to_add_by_hand.is_none());
        assert_eq!(
            fs::read_to_string(dir.path().join(PACKAGES_FILE)).unwrap(),
            r#"{"user": ["bat"]}"#
        );
    }

    #[test]
    fn test_init_updates_only_an_unchanged_old_module() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("flake.nix"), "{}").unwrap();
        fs::write(dir.path().join(PACKAGES_FILE), "{}").unwrap();
        let settings = NixosSettings {
            host: Some("box".to_string()),
            ..NixosSettings::default()
        };
        let module = dir.path().join(MODULE_FILE);

        // Written for alice: updated for alice, whoever runs init
        fs::write(&module, module_source_v1("alice")).unwrap();
        let report = init(Some(dir.path()), &settings, "bob", true).unwrap();
        assert_eq!(report.updated, std::slice::from_ref(&module));
        assert_eq!(
            fs::read_to_string(&module).unwrap(),
            module_source_v1("alice")
        );
        init(Some(dir.path()), &settings, "bob", false).unwrap();
        assert_eq!(fs::read_to_string(&module).unwrap(), module_source("alice"));

        // Changed by hand: left alone, with what to add
        let changed = module_source_v1("alice").replace("[ ]", "[ \"git\" ]");
        fs::write(&module, &changed).unwrap();
        let report = init(Some(dir.path()), &settings, "alice", false).unwrap();
        assert!(report.updated.is_empty());
        assert_eq!(report.to_add_by_hand.as_deref(), Some(UNFREE_SNIPPET));
        assert_eq!(fs::read_to_string(&module).unwrap(), changed);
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
                ("bat".to_string(), Some("pacmagic, user".to_string())),
                ("htop".to_string(), Some("pacmagic, system".to_string()))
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

    #[test]
    fn test_unmoved_inputs() {
        let lock = r#"{
          "root": "root",
          "version": 7,
          "nodes": {
            "root": { "inputs": {
              "nixpkgs": "nixpkgs",
              "home-manager": "home-manager",
              "stable": "nixpkgs_2",
              "follower": ["home-manager", "nixpkgs"]
            } },
            "nixpkgs": { "locked": { "lastModified": 1000000 } },
            "home-manager": { "locked": { "lastModified": 1000000 } },
            "nixpkgs_2": { "locked": {} }
          }
        }"#;
        let now = 1000000 + 94 * 86_400 + 5;
        let gaps = unmoved_inputs(lock, &["nixpkgs".to_string()], now).unwrap();
        assert_eq!(
            gaps,
            vec![
                UpgradeGap::new(
                    "home-manager",
                    "flake input not in update_inputs, last moved 94 days ago"
                ),
                UpgradeGap::new("stable", "flake input not in update_inputs"),
            ]
        );
    }
}
