//! One copy of the program at a time.
//!
//! Two copies would each create their own pair of virtual devices and each
//! install their own hooks, and every key would then be swallowed twice.

use windows::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE};
use windows::Win32::System::Threading::CreateMutexW;
use windows::core::HSTRING;

use crate::error::{Error, Result};

/// A name in the global namespace, so a second copy is noticed even when it
/// runs in another session.
const CLAIM: &str = r"Global\InputRedirect.SingleInstance";

/// Held for as long as this copy runs.
pub struct SingleInstance {
    claim: HANDLE,
}

impl SingleInstance {
    /// Claims the name, or reports that somebody else already holds it.
    pub fn claim() -> Result<Self> {
        let name = HSTRING::from(CLAIM);
        // SAFETY: name lives through both calls. Drop closes each successful
        // handle, including one opened on an existing mutex.
        let (claim, status) = unsafe {
            let handle = CreateMutexW(None, true, &name).map_err(Error::Instance)?;
            (Self { claim: handle }, GetLastError())
        };
        if status == ERROR_ALREADY_EXISTS {
            return Err(Error::AlreadyRunning);
        }
        Ok(claim)
    }
}

impl Drop for SingleInstance {
    fn drop(&mut self) {
        // SAFETY: the handle was created by this type and is closed once.
        unsafe {
            let _ = CloseHandle(self.claim);
        }
    }
}
