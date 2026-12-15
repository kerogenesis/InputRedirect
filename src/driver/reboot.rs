//! Remembering, across a reboot, that a reboot is still owed.
//!
//! Removing the driver leaves the .sys images loaded in the kernel until the
//! machine restarts. A volatile registry value survives the program exiting and
//! disappears when Windows starts again.
//!
//! `REG_OPTION_VOLATILE` is honoured only when the key is *created*, so a key
//! left behind by an older build would keep the flag forever and the program
//! would refuse to start for good. The flag is therefore also cleared
//! explicitly, the moment the driver answers again.

use std::process::{Command, ExitStatus};

use windows::Win32::System::Registry::{HKEY_LOCAL_MACHINE, KEY_WOW64_64KEY, RegDeleteKeyExW};
use windows::core::PCWSTR;
use windows_registry::LOCAL_MACHINE;

use super::{optional_registry_entry, system32, wide};

const KEY_PATH: &str = r"SOFTWARE\InputRedirect";
const VALUE_NAME: &str = "RestartPending";

/// Records that the machine has to restart before the driver is really gone.
pub fn mark_restart_pending() -> windows::core::Result<()> {
    // Replace any persistent key from an older build, but never delete subkeys.
    let path = wide(KEY_PATH);
    // SAFETY: the predefined root is valid and the terminated path outlives the call.
    let deleted = unsafe {
        RegDeleteKeyExW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(path.as_ptr()),
            KEY_WOW64_64KEY.0,
            None,
        )
    };
    optional_registry_entry(deleted.ok())?;

    let key = LOCAL_MACHINE
        .options()
        .write()
        .create()
        .volatile()
        .wow64_64()
        .open(KEY_PATH)?;
    key.set_u32(VALUE_NAME, 1)
}

/// Forgets the flag. Called when the driver is up and answering, which is the
/// one situation in which a restart cannot still be owed.
pub fn clear_restart_pending() {
    if let Ok(key) = LOCAL_MACHINE.options().write().open(KEY_PATH) {
        let _ = key.remove_value(VALUE_NAME);
    }
}

/// True when the driver was removed and the machine has not restarted yet.
#[must_use]
pub fn is_restart_pending() -> bool {
    LOCAL_MACHINE
        .options()
        .read()
        .open(KEY_PATH)
        .and_then(|key| key.get_u32(VALUE_NAME))
        .is_ok_and(|value| value == 1)
}

/// Asks Windows to restart, giving the user a few seconds to read why.
pub fn request_restart() -> bool {
    let status = Command::new(system32("shutdown.exe"))
        .args([
            "/r",
            "/t",
            "5",
            "/c",
            "InputRedirect: finishing the driver removal",
        ])
        .status();
    restart_accepted(status)
}

fn restart_accepted(status: std::io::Result<ExitStatus>) -> bool {
    status.is_ok_and(|status| status.success())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::windows::process::ExitStatusExt;

    #[test]
    fn only_a_successful_shutdown_command_confirms_the_request() {
        assert!(restart_accepted(Ok(ExitStatus::from_raw(0))));
        assert!(!restart_accepted(Ok(ExitStatus::from_raw(1))));
        assert!(!restart_accepted(Err(std::io::ErrorKind::NotFound.into())));
    }
}
