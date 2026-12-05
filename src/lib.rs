pub mod adapters;
pub mod config;
pub mod core;
pub mod platform;

pub use adapters::AdapterRegistry;
pub use config::Config;
pub use core::{
    InstallBehavior, InstallPreUpdateBehavior, Operation, OperationOptions, PacMagicError, Package,
    PackageManager, PackageSource, Result, UpgradeGap, UpgradeReach,
};
pub use platform::PlatformDetector;

/// Main context for PacMagic operations
pub struct PacMagic {
    config: Config,
    registry: AdapterRegistry,
}

impl PacMagic {
    /// Create a new PacMagic instance with default configuration
    pub fn new() -> Result<Self> {
        let config = Config::load()?;
        let registry = AdapterRegistry::from_config(&config);
        Ok(Self { config, registry })
    }

    /// Create a new PacMagic instance with custom configuration
    pub fn with_config(config: Config) -> Self {
        let registry = AdapterRegistry::from_config(&config);
        Self { config, registry }
    }

    /// Get the current configuration
    pub fn config(&self) -> &Config {
        &self.config
    }

    /// Get a mutable reference to the configuration
    pub fn config_mut(&mut self) -> &mut Config {
        &mut self.config
    }

    /// Get the adapter registry
    pub fn registry(&self) -> &AdapterRegistry {
        &self.registry
    }

    /// Auto-detect the best package manager for the current system
    pub fn detect_package_manager(&self) -> Result<std::sync::Arc<dyn PackageManager>> {
        if self.config.general.default_package_manager != "auto" {
            if let Some(pm) = self
                .registry
                .get(&self.config.general.default_package_manager)
            {
                if pm.is_available() {
                    return Ok(pm);
                }
            }
        }

        self.registry.auto_detect()
    }

    /// Handle pre-update/upgrade behavior before installing packages
    fn handle_install_pre_update(
        &self,
        _packages: &[&str],
        options: &OperationOptions,
        pm: &dyn PackageManager,
    ) -> Result<()> {
        use InstallPreUpdateBehavior::*;
        let behavior = self.config.general.install_pre_update_behavior;

        let effective_behavior = match behavior {
            Default => {
                if PlatformDetector::is_rolling_release() {
                    UpdateAndUpgrade
                } else {
                    None
                }
            }
            other => other,
        };

        match effective_behavior {
            UpdateAndUpgrade => {
                pm.update(options)?;
                pm.upgrade_all(options)?;
            }
            UpdateOnly => {
                pm.update(options)?;
            }
            UpdateAndAsk => {
                pm.update(options)?;
                let upgrade_count = self.get_upgrade_count(pm, options).unwrap_or(0);
                if upgrade_count > 0 && self.prompt_upgrade(upgrade_count, options)? {
                    pm.upgrade_all(options)?;
                }
            }
            None => {}
            Default => {}
        }

        Ok(())
    }

    /// Get the number of packages that can be upgraded
    fn get_upgrade_count(
        &self,
        pm: &dyn PackageManager,
        options: &OperationOptions,
    ) -> Result<usize> {
        let pm_name = pm.name();
        let executor =
            core::CommandExecutor::new(options.dry_run, options.verbose).with_show_commands(false);

        let count = match pm_name {
            "pacman" => if options.use_sudo {
                let mut sudo_cmd = std::process::Command::new("sudo");
                sudo_cmd.arg("pacman");
                sudo_cmd.arg("-Qu");
                executor.execute_capture(sudo_cmd).ok()
            } else {
                let mut cmd = std::process::Command::new("pacman");
                cmd.arg("-Qu");
                executor.execute_capture(cmd).ok()
            }
            .map(|output| output.lines().count())
            .unwrap_or(0),
            "paru" => {
                let mut cmd = std::process::Command::new("paru");
                cmd.arg("-Qu");
                executor
                    .execute_capture(cmd)
                    .ok()
                    .map(|output| output.lines().count())
                    .unwrap_or(0)
            }
            "apt" => {
                let mut cmd = std::process::Command::new("apt");
                cmd.arg("list");
                cmd.arg("--upgradable");
                executor
                    .execute_capture(cmd)
                    .ok()
                    .map(|output| {
                        output
                            .lines()
                            .filter(|line| line.contains("/") && !line.starts_with("Listing"))
                            .count()
                            .saturating_sub(1)
                    })
                    .unwrap_or(0)
            }
            "winget" => {
                let mut cmd = std::process::Command::new("winget");
                cmd.arg("upgrade");
                cmd.arg("--disable-interactivity");
                cmd.arg("--accept-source-agreements");
                if options.no_confirm {
                    cmd.arg("--accept-package-agreements");
                }
                executor
                    .execute_capture(cmd)
                    .ok()
                    .map(|output| Self::count_winget_upgrade_output(&output))
                    .unwrap_or(0)
            }
            _ => {
                return Ok(0);
            }
        };

        Ok(count)
    }

    fn count_winget_upgrade_output(output: &str) -> usize {
        crate::adapters::winget::parse_table_rows(output)
            .into_iter()
            .filter(|row| {
                row.get("Id").is_some_and(|id| {
                    !id.is_empty()
                        && id.contains('.')
                        && id
                            .chars()
                            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
                })
            })
            .count()
    }

    /// Prompt the user about upgrading packages
    fn prompt_upgrade(&self, upgrade_count: usize, options: &OperationOptions) -> Result<bool> {
        if options.no_confirm {
            return Ok(true);
        }

        if options.dry_run {
            println!(
                "[dry run] Would prompt: Upgrade {} package(s)?",
                upgrade_count
            );
            return Ok(false);
        }

        print!(
            "{} package(s) can be upgraded. Upgrade now? [y/N]: ",
            upgrade_count
        );
        use std::io::{self, Write};
        io::stdout().flush()?;

        let mut input = String::new();
        io::stdin().read_line(&mut input)?;

        Ok(input.trim().to_lowercase() == "y" || input.trim().to_lowercase() == "yes")
    }

    /// Print what `upgrade-all` left behind. Advisory: a failure to find out
    /// never fails the upgrade that already succeeded
    fn report_upgrade_gaps(&self, pm: &dyn PackageManager, options: &OperationOptions) {
        match pm.upgrade_gaps(options) {
            Ok(gaps) => {
                if let Some(report) = format_upgrade_gaps(&gaps) {
                    println!("{}", report);
                }
            }
            Err(e) => {
                if options.verbose {
                    eprintln!("Could not check for packages left behind: {}", e);
                }
            }
        }
    }

    /// Execute an operation with the detected package manager
    pub fn execute(
        &self,
        operation: Operation,
        packages: &[&str],
        options: &OperationOptions,
    ) -> Result<()> {
        if !packages.is_empty() && operation != Operation::Search {
            core::validate_package_names(packages)?;
        }

        if operation == Operation::Search {
            let query = packages.first().unwrap_or(&"");
            core::validate_search_query(query)?;
        }

        let pm = self.detect_package_manager()?;
        let options = options
            .clone()
            .with_upgrade_reach(self.config.upgrade_reach_for(pm.name()));

        if !pm.supports_operation(operation) {
            return Err(PacMagicError::OperationNotSupported {
                pm: pm.name().to_string(),
                op: operation.to_string(),
            });
        }

        if operation.is_source_filterable() && !pm.supports_source(operation, options.source) {
            return Err(PacMagicError::SourceNotSupported {
                pm: pm.name().to_string(),
                op: operation.to_string(),
                package_source: options.source.to_string(),
            });
        }

        match operation {
            Operation::Install => {
                // The pre-install upgrade must cover every source: upgrading only
                // e.g. AUR packages would leave the system partially upgraded
                let pre_update_options = options.clone().with_source(PackageSource::Any);
                self.handle_install_pre_update(packages, &pre_update_options, &*pm)?;
                pm.install(packages, &options)
            }
            Operation::Remove => pm.remove(packages, &options),
            Operation::Update => pm.update(&options),
            Operation::Upgrade => pm.upgrade(packages, &options),
            Operation::UpgradeAll => {
                pm.upgrade_all(&options)?;
                if self.config.general.upgrade_report && !options.dry_run {
                    self.report_upgrade_gaps(&*pm, &options);
                }
                Ok(())
            }
            Operation::Search => {
                let query = packages.first().unwrap_or(&"");
                let results = pm.search(query, &options)?;
                for pkg in results {
                    println!("{} - {}", pkg.name, pkg.description.unwrap_or_default());
                }
                Ok(())
            }
            Operation::List => {
                let results = pm.list_installed(&options)?;
                for pkg in results {
                    let version = pkg.version.as_deref().unwrap_or("");
                    match pkg.repository.as_deref().filter(|_| options.list_all) {
                        // With --all, say where each package comes from
                        Some(source) => println!("{} {} [{}]", pkg.name, version, source),
                        None => println!("{} {}", pkg.name, version),
                    }
                }
                Ok(())
            }
            Operation::Adopt => pm.adopt(packages, &options),
            Operation::Info => pm.info(packages, &options),
            Operation::Clean => pm.clean(&options),
            Operation::Files => {
                for package in packages {
                    let files = pm.files(package, &options)?;
                    for file in files {
                        println!("{}", file);
                    }
                }
                Ok(())
            }
            Operation::Check => pm.check(&options),
            Operation::Autoremove => pm.autoremove(&options),
            Operation::Owns => {
                let file_or_command = packages.first().ok_or_else(|| {
                    PacMagicError::InvalidOperation(
                        "File or command name required for owns operation".to_string(),
                    )
                })?;
                let package = pm.owns(file_or_command, &options)?;
                println!("{}", package);
                Ok(())
            }
        }
    }
}

/// The report of what `upgrade-all` left behind, one line per reason, or
/// `None` when it left nothing
fn format_upgrade_gaps(gaps: &[UpgradeGap]) -> Option<String> {
    if gaps.is_empty() {
        return None;
    }
    let mut by_reason: Vec<(&str, Vec<&str>)> = Vec::new();
    for gap in gaps {
        match by_reason.iter_mut().find(|(r, _)| *r == gap.reason) {
            Some((_, names)) => names.push(&gap.name),
            None => by_reason.push((&gap.reason, vec![&gap.name])),
        }
    }
    let mut out = format!("Not upgraded ({}):", gaps.len());
    for (reason, names) in by_reason {
        out.push_str(&format!("\n  {}: {}", names.join(", "), reason));
    }
    Some(out)
}

impl Default for PacMagic {
    fn default() -> Self {
        Self::new().unwrap_or_else(|_| Self::with_config(Config::default()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_pacmagic_creation() {
        let pm = PacMagic::new();
        assert!(pm.is_ok());
    }

    #[test]
    fn test_pacmagic_with_config() {
        let config = Config::default();
        let pm = PacMagic::with_config(config);
        assert_eq!(pm.config().general.default_package_manager, "auto");
    }

    #[test]
    fn test_prompt_upgrade_accepts_under_no_confirm() {
        let pm = PacMagic::with_config(Config::default());
        let options = OperationOptions::new().with_no_confirm(true);
        assert!(pm.prompt_upgrade(3, &options).unwrap());
    }

    #[test]
    fn test_validation_prevents_injection() {
        let config = Config::default();
        let pm = PacMagic::with_config(config);
        let options = OperationOptions::default();

        let result = pm.execute(Operation::Install, &["package;ls"], &options);
        assert!(result.is_err());

        let result = pm.execute(Operation::Install, &["package|cat"], &options);
        assert!(result.is_err());
    }

    #[test]
    fn test_search_query_validation() {
        let config = Config::default();
        let pm = PacMagic::with_config(config);
        let options = OperationOptions::default();

        let result = pm.execute(Operation::Search, &["python lib"], &options);
        if let Err(e) = result {
            if matches!(e, PacMagicError::InvalidOperation(_)) {
                let msg = format!("{}", e);
                assert!(
                    !msg.contains("Invalid character"),
                    "Search should allow spaces"
                );
            }
        }

        let result = pm.execute(Operation::Search, &["python;ls"], &options);
        assert!(result.is_err());
        if let Err(e) = result {
            assert!(matches!(e, PacMagicError::InvalidOperation(_)));
        }
    }

    #[test]
    fn test_winget_upgrade_count_parsing() {
        let output = r#"
Name                Id                     Version     Available   Source
---------------------------------------------------------------------------
Git                 Git.Git                2.46.0      2.47.0      winget
Bär                 Bar.Baz                1.0.0       1.1.0       winget

Some footer/status line that should not be counted
"#;

        assert_eq!(PacMagic::count_winget_upgrade_output(output), 2);

        let output_unicode_sep = r#"
Name                Id                     Version     Available   Source
───────────────────────────────────────────────────────────────────────────
Foo                Foo.Bar                 3.0         3.1         winget
"#;
        assert_eq!(PacMagic::count_winget_upgrade_output(output_unicode_sep), 1);
    }

    #[test]
    fn test_format_upgrade_gaps_groups_by_reason() {
        assert_eq!(format_upgrade_gaps(&[]), None);
        let gaps = [
            UpgradeGap::new("zoom", "foreign"),
            UpgradeGap::new("home-manager", "stale input"),
            UpgradeGap::new("slack", "foreign"),
        ];
        assert_eq!(
            format_upgrade_gaps(&gaps).unwrap(),
            "Not upgraded (3):\n  zoom, slack: foreign\n  home-manager: stale input"
        );
    }

    mod package_source_dispatch {
        use super::*;
        use std::sync::{Arc, Mutex};

        /// Records each call with the source it received; accepts `Any` and `User` only
        #[derive(Default)]
        struct RecordingPackageManager {
            calls: Mutex<Vec<(&'static str, PackageSource)>>,
            reaches: Mutex<Vec<UpgradeReach>>,
        }

        impl RecordingPackageManager {
            fn record(&self, call: &'static str, options: &OperationOptions) -> Result<()> {
                self.calls.lock().unwrap().push((call, options.source));
                Ok(())
            }

            fn calls(&self) -> Vec<(&'static str, PackageSource)> {
                self.calls.lock().unwrap().clone()
            }
        }

        impl PackageManager for RecordingPackageManager {
            fn name(&self) -> &str {
                "recording"
            }

            fn command_names(&self) -> &[&str] {
                &["recording"]
            }

            fn is_available(&self) -> bool {
                true
            }

            fn supports_operation(&self, _operation: Operation) -> bool {
                true
            }

            fn supports_source(&self, _operation: Operation, source: PackageSource) -> bool {
                source != PackageSource::Official
            }

            fn install(&self, _packages: &[&str], options: &OperationOptions) -> Result<()> {
                self.record("install", options)
            }

            fn remove(&self, _packages: &[&str], options: &OperationOptions) -> Result<()> {
                self.record("remove", options)
            }

            fn update(&self, options: &OperationOptions) -> Result<()> {
                self.record("update", options)
            }

            fn upgrade(&self, _packages: &[&str], options: &OperationOptions) -> Result<()> {
                self.record("upgrade", options)
            }

            fn upgrade_all(&self, options: &OperationOptions) -> Result<()> {
                self.reaches.lock().unwrap().push(options.upgrade_reach);
                self.record("upgrade_all", options)
            }

            fn upgrade_gaps(&self, options: &OperationOptions) -> Result<Vec<UpgradeGap>> {
                self.record("upgrade_gaps", options).map(|_| vec![])
            }

            fn search(&self, _query: &str, options: &OperationOptions) -> Result<Vec<Package>> {
                self.record("search", options).map(|_| vec![])
            }

            fn list_installed(&self, options: &OperationOptions) -> Result<Vec<Package>> {
                self.record("list_installed", options).map(|_| vec![])
            }

            fn info(&self, _packages: &[&str], options: &OperationOptions) -> Result<()> {
                self.record("info", options)
            }

            fn clean(&self, options: &OperationOptions) -> Result<()> {
                self.record("clean", options)
            }

            fn files(&self, _package: &str, options: &OperationOptions) -> Result<Vec<String>> {
                self.record("files", options).map(|_| vec![])
            }

            fn check(&self, options: &OperationOptions) -> Result<()> {
                self.record("check", options)
            }

            fn autoremove(&self, options: &OperationOptions) -> Result<()> {
                self.record("autoremove", options)
            }

            fn owns(&self, _file_or_command: &str, options: &OperationOptions) -> Result<String> {
                self.record("owns", options).map(|_| String::new())
            }
        }

        fn pacmagic_with(pm: Arc<RecordingPackageManager>) -> PacMagic {
            let mut config = Config::default();
            config.general.default_package_manager = "recording".to_string();
            config.general.install_pre_update_behavior = InstallPreUpdateBehavior::UpdateAndUpgrade;
            let mut registry = AdapterRegistry::new();
            registry.register(pm);
            PacMagic { config, registry }
        }

        #[test]
        fn test_pre_install_upgrade_ignores_source() {
            let pm = Arc::new(RecordingPackageManager::default());
            let options = OperationOptions::new().with_source(PackageSource::User);

            pacmagic_with(pm.clone())
                .execute(Operation::Install, &["foo"], &options)
                .unwrap();

            assert_eq!(
                pm.calls(),
                vec![
                    ("update", PackageSource::Any),
                    ("upgrade_all", PackageSource::Any),
                    ("install", PackageSource::User),
                ]
            );
        }

        #[test]
        fn test_upgrade_all_resolves_reach_and_reports() {
            let pm = Arc::new(RecordingPackageManager::default());
            let mut pacmagic = pacmagic_with(pm.clone());
            pacmagic.config.general.upgrade_reach = UpgradeReach::Native;
            pacmagic.config.package_managers.insert(
                "recording".to_string(),
                config::PackageManagerConfig {
                    upgrade_reach: Some(UpgradeReach::Everything),
                    ..Default::default()
                },
            );
            // The caller's reach is overridden by the configured one
            let options = OperationOptions::new().with_upgrade_reach(UpgradeReach::Native);

            pacmagic
                .execute(Operation::UpgradeAll, &[], &options)
                .unwrap();

            assert_eq!(*pm.reaches.lock().unwrap(), vec![UpgradeReach::Everything]);
            assert_eq!(
                pm.calls(),
                vec![
                    ("upgrade_all", PackageSource::Any),
                    ("upgrade_gaps", PackageSource::Any),
                ]
            );
        }

        #[test]
        fn test_no_upgrade_report_when_off_or_dry_run() {
            let pm = Arc::new(RecordingPackageManager::default());
            let mut pacmagic = pacmagic_with(pm.clone());
            pacmagic.config.general.upgrade_report = false;

            pacmagic
                .execute(Operation::UpgradeAll, &[], &OperationOptions::new())
                .unwrap();
            // Nor is there a report after a dry run, whose upgrade did nothing
            pacmagic.config.general.upgrade_report = true;
            pacmagic
                .execute(
                    Operation::UpgradeAll,
                    &[],
                    &OperationOptions::new().with_dry_run(true),
                )
                .unwrap();

            assert_eq!(
                pm.calls(),
                vec![
                    ("upgrade_all", PackageSource::Any),
                    ("upgrade_all", PackageSource::Any),
                ]
            );
        }

        #[test]
        fn test_unsupported_source_is_rejected() {
            let pm = Arc::new(RecordingPackageManager::default());
            let options = OperationOptions::new().with_source(PackageSource::Official);

            let result = pacmagic_with(pm.clone()).execute(Operation::Search, &["foo"], &options);

            assert!(matches!(
                result,
                Err(PacMagicError::SourceNotSupported { .. })
            ));
            assert!(pm.calls().is_empty());
        }

        #[test]
        fn test_source_ignored_for_unfilterable_operation() {
            let pm = Arc::new(RecordingPackageManager::default());
            let options = OperationOptions::new().with_source(PackageSource::Official);

            pacmagic_with(pm.clone())
                .execute(Operation::Clean, &[], &options)
                .unwrap();

            assert_eq!(pm.calls(), vec![("clean", PackageSource::Official)]);
        }
    }
}
