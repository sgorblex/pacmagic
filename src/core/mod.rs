pub mod error;
pub mod executor;
pub mod operation;
pub mod package;
pub mod traits;
pub mod validation;

pub use error::{PacMagicError, Result};
pub use executor::CommandExecutor;
pub use operation::{
    InstallBehavior, InstallPreUpdateBehavior, Operation, OperationOptions, PackageSource,
    UpgradeReach,
};
pub use package::{Package, UpgradeGap};
pub use traits::PackageManager;
pub use validation::{validate_package_name, validate_package_names, validate_search_query};
