use crate::core::{
    CommandExecutor, InstallBehavior, Operation, OperationOptions, Package, PackageManager,
    PackageSource, Result, UpgradeGap, UpgradeReach,
};
use std::process::Command;

pub struct Paru;

impl Paru {
    pub fn new() -> Self {
        Self
    }

    fn build_command(&self, options: &OperationOptions) -> Command {
        let mut cmd = Command::new("paru");

        if options.no_confirm {
            cmd.arg("--noconfirm");
        }

        if options.verbose {
            cmd.arg("-v");
        }

        cmd
    }

    /// Flag restricting sync operations to repository (`--repo`) or AUR (`--aur`) packages
    fn sync_source_flag(source: PackageSource) -> Option<&'static str> {
        match source {
            PackageSource::Any => None,
            PackageSource::Official => Some("--repo"),
            PackageSource::User => Some("--aur"),
        }
    }
}

/// Suffixes of AUR packages built from a version-control checkout, which only
/// `--devel` checks for new commits
const VCS_SUFFIXES: &[&str] = &["-git", "-svn", "-hg", "-bzr", "-darcs", "-fossil", "-cvs"];

/// What `upgrade-all` with this source and reach leaves among the foreign
/// (AUR) packages
fn foreign_gaps(
    foreign: Vec<String>,
    source: PackageSource,
    reach: UpgradeReach,
) -> Vec<UpgradeGap> {
    foreign
        .into_iter()
        .filter_map(|name| {
            if source == PackageSource::Official {
                Some(UpgradeGap::new(name, "AUR packages, skipped by --official"))
            } else if reach == UpgradeReach::Native
                && VCS_SUFFIXES.iter().any(|s| name.ends_with(s))
            {
                Some(UpgradeGap::new(
                    name,
                    "VCS packages, only checked with upgrade_reach = \"everything\" (paru --devel)",
                ))
            } else {
                None
            }
        })
        .collect()
}

impl Default for Paru {
    fn default() -> Self {
        Self::new()
    }
}

impl PackageManager for Paru {
    fn name(&self) -> &str {
        "paru"
    }

    fn command_names(&self) -> &[&str] {
        &["paru"]
    }

    fn is_available(&self) -> bool {
        which::which("paru").is_ok()
    }

    fn priority(&self) -> u8 {
        #[cfg(target_os = "linux")]
        {
            if std::path::Path::new("/etc/arch-release").exists() {
                return 100;
            }
        }
        50
    }

    fn supports_operation(&self, operation: Operation) -> bool {
        matches!(
            operation,
            Operation::Install
                | Operation::Remove
                | Operation::Update
                | Operation::Upgrade
                | Operation::UpgradeAll
                | Operation::Search
                | Operation::List
                | Operation::Info
                | Operation::Clean
                | Operation::Files
                | Operation::Check
                | Operation::Autoremove
                | Operation::Owns
        )
    }

    fn supports_source(&self, operation: Operation, _source: PackageSource) -> bool {
        operation.is_source_filterable()
    }

    fn install(&self, packages: &[&str], options: &OperationOptions) -> Result<()> {
        let executor = CommandExecutor::new(options.dry_run, options.verbose)
            .with_show_commands(options.show_commands);

        if options.install_behavior == InstallBehavior::Abort {
            let installed =
                self.list_installed(&options.clone().with_source(PackageSource::Any))?;
            let installed_names: std::collections::HashSet<String> =
                installed.iter().map(|p| p.name.clone()).collect();
            let mut already_installed = Vec::new();
            for package in packages {
                if installed_names.contains(*package) {
                    already_installed.push(*package);
                }
            }
            if !already_installed.is_empty() {
                return Err(crate::core::error::PacMagicError::ExecutionError(format!(
                    "Package(s) already installed: {}",
                    already_installed.join(", ")
                )));
            }
        }

        let mut cmd = self.build_command(options);
        cmd.arg("-S");
        cmd.args(Self::sync_source_flag(options.source));

        match options.install_behavior {
            InstallBehavior::Reinstall => {
                cmd.args(packages);
            }
            InstallBehavior::Skip => {
                let installed =
                    self.list_installed(&options.clone().with_source(PackageSource::Any))?;
                let installed_names: std::collections::HashSet<String> =
                    installed.iter().map(|p| p.name.clone()).collect();
                let mut skipped = Vec::new();
                let mut to_install = Vec::new();
                for package in packages {
                    if installed_names.contains(*package) {
                        skipped.push(*package);
                    } else {
                        to_install.push(*package);
                    }
                }
                if !skipped.is_empty() {
                    log::info!(
                        "Skipping already installed package(s): {}",
                        skipped.join(", ")
                    );
                }
                if to_install.is_empty() {
                    return Ok(());
                }
                cmd.arg("--needed");
                cmd.args(&to_install);
            }
            InstallBehavior::Upgrade | InstallBehavior::Default | InstallBehavior::Abort => {
                cmd.args(packages);
            }
        }

        cmd.args(&options.extra_flags);

        executor.execute_interactive(cmd)
    }

    fn remove(&self, packages: &[&str], options: &OperationOptions) -> Result<()> {
        let executor = CommandExecutor::new(options.dry_run, options.verbose)
            .with_show_commands(options.show_commands);
        let mut cmd = self.build_command(options);

        cmd.arg("-R");
        cmd.args(packages);
        cmd.args(&options.extra_flags);

        executor.execute_interactive(cmd)
    }

    fn update(&self, options: &OperationOptions) -> Result<()> {
        let executor = CommandExecutor::new(options.dry_run, options.verbose)
            .with_show_commands(options.show_commands);
        let mut cmd = self.build_command(options);

        cmd.arg("-Sy");
        cmd.args(&options.extra_flags);

        executor.execute_interactive(cmd)
    }

    fn upgrade(&self, packages: &[&str], options: &OperationOptions) -> Result<()> {
        self.install(packages, options)
    }

    fn upgrade_all(&self, options: &OperationOptions) -> Result<()> {
        let executor = CommandExecutor::new(options.dry_run, options.verbose)
            .with_show_commands(options.show_commands);
        let mut cmd = self.build_command(options);

        cmd.arg("-Su");
        cmd.args(Self::sync_source_flag(options.source));
        // --devel checks AUR packages, which --repo leaves out
        if options.upgrade_reach == UpgradeReach::Everything
            && options.source != PackageSource::Official
        {
            cmd.arg("--devel");
        }
        cmd.args(&options.extra_flags);

        executor.execute_interactive(cmd)
    }

    fn upgrade_gaps(&self, options: &OperationOptions) -> Result<Vec<UpgradeGap>> {
        if options.source == PackageSource::User {
            return Ok(Vec::new());
        }
        let foreign = super::pacman::foreign_packages(options.verbose)?;
        Ok(foreign_gaps(foreign, options.source, options.upgrade_reach))
    }

    fn search(&self, query: &str, options: &OperationOptions) -> Result<Vec<Package>> {
        let executor = CommandExecutor::new(options.dry_run, options.verbose)
            .with_show_commands(options.show_commands);
        let mut cmd = Command::new("paru");

        cmd.arg("-Ss");
        cmd.args(Self::sync_source_flag(options.source));
        cmd.arg(query);

        let output = executor.execute_capture(cmd)?;

        let mut packages = Vec::new();
        let lines: Vec<&str> = output.lines().collect();

        let mut i = 0;
        while i < lines.len() {
            let line = lines[i];
            if line.is_empty() {
                i += 1;
                continue;
            }

            if let Some((repo_name, rest)) = line.split_once(' ') {
                let parts: Vec<&str> = repo_name.split('/').collect();
                if parts.len() == 2 {
                    let name = parts[1].to_string();
                    let version = rest.split_whitespace().next().map(|s| s.to_string());
                    let installed = line.contains("[installed]");

                    let mut pkg = Package::new(name, "paru".to_string())
                        .with_installed(installed)
                        .with_repository(parts[0].to_string());

                    if let Some(v) = version {
                        pkg = pkg.with_version(v);
                    }

                    if i + 1 < lines.len() {
                        let desc_line = lines[i + 1];
                        if !desc_line.trim().is_empty() && desc_line.starts_with("    ") {
                            pkg.description = Some(desc_line.trim().to_string());
                        }
                    }

                    packages.push(pkg);
                }
            }

            i += 1;
        }

        Ok(packages)
    }

    fn list_installed(&self, options: &OperationOptions) -> Result<Vec<Package>> {
        let executor = CommandExecutor::new(options.dry_run, options.verbose)
            .with_show_commands(options.show_commands);
        let mut cmd = Command::new("paru");

        cmd.arg("-Q");
        cmd.args(super::pacman::list_source_flag(options.source));

        let output = executor.execute_capture(cmd)?;

        let packages: Vec<Package> = output
            .lines()
            .filter(|line| !line.is_empty())
            .filter_map(|line| {
                let parts: Vec<&str> = line.split_whitespace().collect();
                if parts.len() >= 2 {
                    Some(
                        Package::new(parts[0].to_string(), "paru".to_string())
                            .with_version(parts[1].to_string())
                            .with_installed(true),
                    )
                } else {
                    None
                }
            })
            .collect();

        Ok(packages)
    }

    fn info(&self, packages: &[&str], options: &OperationOptions) -> Result<()> {
        let executor = CommandExecutor::new(options.dry_run, options.verbose)
            .with_show_commands(options.show_commands);
        let mut cmd = Command::new("paru");

        cmd.arg("-Si");
        cmd.args(Self::sync_source_flag(options.source));
        cmd.args(packages);
        cmd.args(&options.extra_flags);

        executor.execute_interactive(cmd)
    }

    fn clean(&self, options: &OperationOptions) -> Result<()> {
        let executor = CommandExecutor::new(options.dry_run, options.verbose)
            .with_show_commands(options.show_commands);
        let mut cmd = self.build_command(options);

        cmd.arg("-Sc");
        cmd.args(&options.extra_flags);

        executor.execute_interactive(cmd)
    }

    fn files(&self, package: &str, options: &OperationOptions) -> Result<Vec<String>> {
        let executor = CommandExecutor::new(options.dry_run, options.verbose)
            .with_show_commands(options.show_commands);
        let mut cmd = Command::new("paru");

        cmd.arg("-Ql");
        cmd.arg(package);

        let output = executor.execute_capture(cmd)?;

        Ok(output
            .lines()
            .filter_map(|line| line.split_once(' ').map(|(_, path)| path.to_string()))
            .collect())
    }

    fn check(&self, options: &OperationOptions) -> Result<()> {
        let executor = CommandExecutor::new(options.dry_run, options.verbose)
            .with_show_commands(options.show_commands);
        let mut cmd = Command::new("paru");

        cmd.arg("-Dk");
        cmd.args(&options.extra_flags);

        executor.execute_checked(cmd)
    }

    fn autoremove(&self, options: &OperationOptions) -> Result<()> {
        let executor = CommandExecutor::new(options.dry_run, options.verbose)
            .with_show_commands(options.show_commands);

        let mut list_cmd = Command::new("paru");
        list_cmd.arg("-Qtdq");

        // `paru -Qtdq` exits with status 1 when there are no orphans, which
        // just means there is nothing to remove
        let output = executor.execute_capture_accepting(list_cmd, &[1])?;
        let orphans: Vec<&str> = output.lines().filter(|line| !line.is_empty()).collect();

        if orphans.is_empty() {
            return Ok(());
        }

        let mut remove_cmd = self.build_command(options);
        remove_cmd.arg("-Rns");
        remove_cmd.args(orphans);
        remove_cmd.args(&options.extra_flags);

        executor.execute_interactive(remove_cmd)
    }

    fn owns(&self, file_or_command: &str, options: &OperationOptions) -> Result<String> {
        let executor = CommandExecutor::new(options.dry_run, options.verbose)
            .with_show_commands(options.show_commands);

        let path = if std::path::Path::new(file_or_command).exists() {
            file_or_command.to_string()
        } else {
            let mut which_cmd = Command::new("which");
            which_cmd.arg(file_or_command);
            match executor.execute_capture(which_cmd) {
                Ok(output) => {
                    let resolved = output.trim().to_string();
                    if resolved.is_empty() {
                        return Err(crate::core::error::PacMagicError::ExecutionError(format!(
                            "Command '{}' not found in PATH",
                            file_or_command
                        )));
                    }
                    resolved
                }
                Err(_) => {
                    return Err(crate::core::error::PacMagicError::ExecutionError(format!(
                        "File or command '{}' not found",
                        file_or_command
                    )));
                }
            }
        };

        let mut cmd = Command::new("paru");
        cmd.arg("-Qo");
        cmd.arg(&path);

        let output = executor.execute_capture(cmd)?;

        let package = output
            .lines()
            .next()
            .and_then(|line| {
                if let Some(pos) = line.find("owned by") {
                    line[pos + 8..]
                        .split_whitespace()
                        .next()
                        .map(|s| s.to_string())
                } else {
                    None
                }
            })
            .ok_or_else(|| {
                crate::core::error::PacMagicError::ExecutionError(
                    "No package found for the given file or command".to_string(),
                )
            })?;

        Ok(package)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_paru_creation() {
        let paru = Paru::new();
        assert_eq!(paru.name(), "paru");
    }

    #[test]
    fn test_operation_support() {
        let paru = Paru::new();
        assert!(paru.supports_operation(Operation::Install));
        assert!(paru.supports_operation(Operation::Search));
        assert!(paru.supports_operation(Operation::Autoremove));
    }

    #[test]
    fn test_priority_higher_than_pacman() {
        let paru = Paru::new();
        let pacman = crate::adapters::pacman::Pacman::new();
        assert!(paru.priority() > pacman.priority());
    }

    #[test]
    fn test_source_support() {
        let paru = Paru::new();
        for source in [PackageSource::Official, PackageSource::User] {
            assert!(paru.supports_source(Operation::Install, source));
            assert!(paru.supports_source(Operation::UpgradeAll, source));
            assert!(paru.supports_source(Operation::Search, source));
            assert!(paru.supports_source(Operation::List, source));
            assert!(paru.supports_source(Operation::Info, source));
        }
    }

    #[test]
    fn test_sync_source_flag() {
        assert_eq!(Paru::sync_source_flag(PackageSource::Any), None);
        assert_eq!(
            Paru::sync_source_flag(PackageSource::Official),
            Some("--repo")
        );
        assert_eq!(Paru::sync_source_flag(PackageSource::User), Some("--aur"));
    }

    #[test]
    fn test_foreign_gaps() {
        let foreign = || vec!["zoom".to_string(), "neovim-git".to_string()];
        let names =
            |gaps: Vec<UpgradeGap>| -> Vec<String> { gaps.into_iter().map(|g| g.name).collect() };

        assert!(foreign_gaps(foreign(), PackageSource::Any, UpgradeReach::Everything).is_empty());
        assert_eq!(
            names(foreign_gaps(
                foreign(),
                PackageSource::Any,
                UpgradeReach::Native
            )),
            vec!["neovim-git"]
        );
        assert_eq!(
            names(foreign_gaps(
                foreign(),
                PackageSource::Official,
                UpgradeReach::Everything
            )),
            vec!["zoom", "neovim-git"]
        );
    }
}
