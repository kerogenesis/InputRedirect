//! Every failure path reports through one error type, as a sentence the console
//! prints unchanged.
//!
//! There is deliberately no `#[from] std::io::Error`: each I/O failure happens
//! where the program knows what it was doing, and that sentence is worth more
//! than "access denied" on its own.

use thiserror::Error;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, Error)]
pub enum Error {
    #[error("administrator rights are required")]
    NotElevated,

    #[error("another copy of InputRedirect is already running")]
    AlreadyRunning,

    #[error("could not claim the application instance: {0}")]
    Instance(#[source] windows::core::Error),

    #[error("could not check whether the driver is installed: {0}")]
    DriverLookup(#[source] windows::core::Error),

    #[error("could not list installed driver packages ({0})")]
    PackageList(std::process::ExitStatus),

    #[error("could not register the console close handler: {0}")]
    ConsoleHandler(#[source] windows::core::Error),

    #[error("the driver files could not be prepared: {0}")]
    Payload(String),

    #[error("the driver could not be installed: {0}")]
    Install(String),

    /// The driver package is in place, but the copy Windows has loaded is not
    /// it, and will not be until the machine restarts. Kept apart from
    /// `Install` because nothing is wrong and nothing is worth retrying: the
    /// answer is a restart, and saying so is the whole point.
    #[error("the computer has to be restarted first: {0}")]
    RestartRequired(String),

    #[error("the driver could not be removed: {0}")]
    Uninstall(String),

    #[error("the driver is installed but not reachable: {0}")]
    Device(String),

    #[error("the virtual {device} could not be created: {reason}")]
    VirtualDevice {
        device: &'static str,
        reason: String,
    },

    #[error("the input hooks could not be installed: {0}")]
    Hook(String),

    /// An argument on the command line was not understood. Kept apart from the
    /// driver failures because nothing was attempted: the program refuses the
    /// line before it touches the console or the driver.
    #[error("{0}")]
    Usage(String),
}
