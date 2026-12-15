//! Everything that talks to the signed Logitech driver stack.

// Keep the Rust and Win32 names identical without encoding the literal at runtime.
macro_rules! windows_string {
    ($name:ident, $wide:ident, $text:literal) => {
        const $name: &str = $text;
        const $wide: windows::core::PCWSTR = windows::core::w!($text);
    };
}

mod device;
mod ghub;
mod holders;
pub mod install;
mod ioctl;
mod payload;
mod process;
mod reboot;
mod service;
mod version;

pub use payload::ExtractedDrivers;
pub use reboot::{
    clear_restart_pending, is_restart_pending, mark_restart_pending, request_restart,
};

use std::ffi::OsString;
use std::fmt;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError, TryLockError};
use std::thread::sleep;
use std::time::{Duration, Instant};

pub use self::device::RepeatError;
use self::device::{CoreConnection, VirtualDeviceId};
pub use self::ioctl::IoctlError;
use crate::error::{Error, Result};
use crate::hid::{KeyboardReport, MouseReport};

const REMOVAL_TIMEOUT: Duration = Duration::from_secs(3);
const REMOVAL_POLL: Duration = Duration::from_millis(50);
const REOPEN_TIMEOUT: Duration = Duration::from_secs(10);
const PLUG_ATTEMPTS: u32 = 4;
const RETRY_PAUSE: Duration = Duration::from_millis(300);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    PreparingFiles,
    ClosingLogitechSoftware,
    InstallingDriver,
    ReplacingDriver(version::VersionMismatch),
    DriverReady,
    CleaningPreviousSession,
    RebuildingBus,
    CreatingVirtualDevices,
    KeyboardReady,
    MouseReady,
    Connected,
}

impl fmt::Display for Step {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = match self {
            Self::PreparingFiles => "Preparing the driver files",
            Self::ClosingLogitechSoftware => {
                "Closing Logitech software that would block the virtual devices"
            }
            Self::InstallingDriver => "Installing the Logitech driver, this only happens once",
            Self::ReplacingDriver(mismatch) => {
                return write!(
                    formatter,
                    "Replacing the installed Logitech driver, version {}, with the {} this program \
                     speaks to",
                    mismatch.installed, mismatch.bundled
                );
            }
            Self::DriverReady => "Logitech driver is installed and up to date",
            Self::CleaningPreviousSession => "Cleaned up devices left behind by a previous session",
            Self::RebuildingBus => "Rebuilding the virtual bus, this takes a few seconds",
            Self::CreatingVirtualDevices => "Creating the virtual keyboard and mouse",
            Self::KeyboardReady => "Virtual keyboard is in place",
            Self::MouseReady => "Virtual mouse is in place",
            Self::Connected => "Connected to the driver",
        };
        formatter.write_str(text)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ConnectionState {
    #[default]
    Closed,
    Open,
    Busy,
}

impl ConnectionState {
    fn from_probe(probe: std::result::Result<bool, IoctlError>) -> Self {
        match probe {
            Ok(true) => Self::Open,
            Err(IoctlError::Busy) => Self::Busy,
            Ok(false) | Err(_) => Self::Closed,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Status {
    pub connection: ConnectionState,
    pub virtual_keyboard: bool,
    pub virtual_mouse: bool,
}

#[derive(Default)]
struct PluggedDevices {
    keyboard: Option<VirtualDeviceId>,
    mouse: Option<VirtualDeviceId>,
}

// The console can close before the driver reaches the redirect engine, or
// while App still owns it. Neither path can rely on the last Arc being dropped.
static WATCHDOG: Mutex<Option<ghub::Watchdog>> = Mutex::new(None);

struct WatchdogGuard;

impl WatchdogGuard {
    fn start() -> Result<Self> {
        let mut slot = WATCHDOG.lock().unwrap_or_else(PoisonError::into_inner);
        if is_shutting_down() {
            return Err(shutdown_error());
        }
        *slot = Some(ghub::Watchdog::start()?);
        Ok(Self)
    }
}

impl Drop for WatchdogGuard {
    fn drop(&mut self) {
        stop_watchdog();
    }
}

pub fn stop_watchdog() {
    // Keep the lock until the worker has stopped and restoration has finished.
    *WATCHDOG.lock().unwrap_or_else(PoisonError::into_inner) = None;
}

pub struct Driver {
    connection: Mutex<CoreConnection>,
    plugged: Mutex<PluggedDevices>,
    payload: ExtractedDrivers,
    _watchdog: WatchdogGuard,
}

impl Driver {
    pub fn connect(mut on_step: impl FnMut(Step)) -> Result<Self> {
        if !is_elevated() {
            return Err(Error::NotElevated);
        }
        on_step(Step::PreparingFiles);
        let payload = ExtractedDrivers::unpack()?;

        if ghub::blockers_running() {
            on_step(Step::ClosingLogitechSoftware);
        }
        let watchdog = WatchdogGuard::start()?;

        service::stop_all();

        if service::driver_installed() {
            match version::mismatch(payload.directory()) {
                None => {
                    on_step(Step::DriverReady);
                    install::sanitize_root_devices(payload.directory())?;
                }
                Some(mismatch) => {
                    on_step(Step::ReplacingDriver(mismatch));
                    install::replace(payload.directory())?;
                    on_step(Step::DriverReady);
                }
            }
        } else {
            on_step(Step::InstallingDriver);
            install::install(payload.directory())?;
            on_step(Step::DriverReady);
        }

        service::start_all();
        reboot::clear_restart_pending();

        if install::remove_leftover_devices() > 0 {
            on_step(Step::CleaningPreviousSession);
            wait_for_empty_bus();
        }

        let connection = open_within_timeout()?;
        on_step(Step::Connected);
        let driver = Self {
            connection: Mutex::new(connection),
            plugged: Mutex::new(PluggedDevices::default()),
            payload,
            _watchdog: watchdog,
        };
        driver.create_virtual_devices(&mut on_step)?;
        Ok(driver)
    }

    pub fn recreate_virtual_devices(&self, mut on_step: impl FnMut(Step)) -> Result<()> {
        let refused = self.unplug_virtual_devices();
        if refused.is_empty() && wait_for_empty_bus() {
            sleep(Duration::from_millis(200));
            return self.create_virtual_devices(&mut on_step);
        }

        on_step(Step::RebuildingBus);
        install::remove_leftover_devices();
        self.rebuild_bus()?;
        if !wait_for_empty_bus() {
            return Err(Error::Device(format!(
                "the virtual {refused} did not leave the bus even after rebuilding it; a restart \
                 of Windows will clear it"
            )));
        }
        sleep(Duration::from_millis(200));
        self.create_virtual_devices(&mut on_step)
    }
    fn rebuild_bus(&self) -> Result<()> {
        self.connection().close();
        install::remove_leftover_devices();
        service::stop_all();

        // A re-bind asked while the LampArray service still holds the device
        // open is vetoed by Windows without a word, so the blockers are stopped
        // here, right before the re-bind, and a refusal is worth failing over
        // rather than carrying on next to a bus with its stale state intact.
        if !ghub::stop_blockers() {
            return Err(Error::Device(ghub::LAMP_STILL_HOLDING.to_owned()));
        }

        let _ = install::bind_root_device(self.payload.directory())?;
        service::start_all();
        wait_for_empty_bus();
        sleep(Duration::from_millis(400));
        self.reopen()
    }

    fn reopen(&self) -> Result<()> {
        *self.connection() = open_within_timeout()?;
        Ok(())
    }

    fn create_virtual_devices(&self, on_step: &mut impl FnMut(Step)) -> Result<()> {
        on_step(Step::CreatingVirtualDevices);
        if self.plug_both_devices(on_step).is_ok() {
            return Ok(());
        }

        self.unplug_virtual_devices();
        on_step(Step::RebuildingBus);
        self.rebuild_bus()?;
        wait_for_empty_bus();
        sleep(Duration::from_millis(200));

        self.plug_both_devices(on_step)
    }

    fn plug_both_devices(&self, on_step: &mut impl FnMut(Step)) -> Result<()> {
        self.plug_keyboard()?;
        on_step(Step::KeyboardReady);
        sleep(Duration::from_millis(100));

        if let Err(error) = self.plug_mouse() {
            self.unplug_virtual_devices();
            return Err(error);
        }
        on_step(Step::MouseReady);
        Ok(())
    }

    fn plug_keyboard(&self) -> Result<()> {
        let id = self.plug_if_active(CoreConnection::plug_keyboard)?;
        self.plugged_devices().keyboard = Some(id);
        Ok(())
    }

    fn plug_mouse(&self) -> Result<()> {
        let id = self.plug_if_active(CoreConnection::plug_mouse)?;
        self.plugged_devices().mouse = Some(id);
        Ok(())
    }

    fn plug_if_active(
        &self,
        plug: impl Fn(&CoreConnection) -> Result<VirtualDeviceId>,
    ) -> Result<VirtualDeviceId> {
        if is_shutting_down() {
            return Err(shutdown_error());
        }
        let id = keep_trying(|| plug(&self.connection()))?;
        if is_shutting_down() {
            let _ = self.connection().unplug(id);
            return Err(shutdown_error());
        }
        Ok(id)
    }

    fn unplug_virtual_devices(&self) -> UnplugFailures {
        let mut failures = UnplugFailures::default();
        let mut plugged = self.plugged_devices();

        let keyboard_unplugged = if let Some(id) = plugged.keyboard {
            if self.connection().unplug(id).is_ok() {
                plugged.keyboard = None;
                true
            } else {
                failures.keyboard = true;
                false
            }
        } else {
            false
        };

        // Give the driver and PnP manager time to tear down the first device
        // before requesting the second one.
        if keyboard_unplugged && plugged.mouse.is_some() {
            sleep(Duration::from_millis(350));
        }

        if let Some(id) = plugged.mouse {
            if self.connection().unplug(id).is_ok() {
                plugged.mouse = None;
            } else {
                failures.mouse = true;
            }
        }

        failures
    }

    fn plugged_devices(&self) -> MutexGuard<'_, PluggedDevices> {
        self.plugged.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn connection(&self) -> MutexGuard<'_, CoreConnection> {
        self.connection
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn try_connection(&self) -> std::result::Result<MutexGuard<'_, CoreConnection>, IoctlError> {
        match self.connection.try_lock() {
            Ok(connection) => Ok(connection),
            Err(TryLockError::Poisoned(poisoned)) => Ok(poisoned.into_inner()),
            Err(TryLockError::WouldBlock) => Err(IoctlError::Busy),
        }
    }

    pub fn send_keyboard(&self, report: KeyboardReport) -> std::result::Result<(), IoctlError> {
        self.try_connection()?.send_keyboard(report)
    }

    pub fn send_keyboard_repeat(
        &self,
        release: KeyboardReport,
        press: KeyboardReport,
    ) -> std::result::Result<(), RepeatError> {
        let Ok(connection) = self.try_connection() else {
            return Err(RepeatError::NothingSent);
        };
        connection.send_keyboard_repeat(release, press)
    }

    pub fn send_mouse(&self, report: MouseReport) -> std::result::Result<(), IoctlError> {
        self.try_connection()?.send_mouse(report)
    }

    pub fn release_everything(&self) {
        let _ = self.send_keyboard(KeyboardReport::EMPTY);
        let _ = self.send_mouse(MouseReport::EMPTY);
    }

    pub fn release_keyboard_waiting(&self) -> std::result::Result<(), IoctlError> {
        self.connection().send_keyboard(KeyboardReport::EMPTY)
    }

    pub fn release_mouse_waiting(&self) -> std::result::Result<(), IoctlError> {
        self.connection().send_mouse(MouseReport::EMPTY)
    }

    pub fn park(&self) {
        self.release_everything();
        let _ = self.unplug_virtual_devices();
        install::remove_leftover_devices();
    }

    #[must_use]
    pub fn status(&self) -> Status {
        let plugged = self.plugged_devices();
        let probe = self.try_connection().map(|connection| connection.is_open());
        Status {
            connection: ConnectionState::from_probe(probe),
            virtual_keyboard: plugged.keyboard.is_some(),
            virtual_mouse: plugged.mouse.is_some(),
        }
    }

    pub fn remove(self) -> Result<()> {
        self.release_everything();
        self.unplug_virtual_devices();
        self.connection().close();
        force_uninstall()
    }
}

pub fn force_uninstall() -> Result<()> {
    install::remove_leftover_devices();
    install::remove_root_device();
    install::uninstall()
}

impl Drop for Driver {
    fn drop(&mut self) {
        self.park();
    }
}

#[derive(Default)]
struct UnplugFailures {
    keyboard: bool,
    mouse: bool,
}

impl UnplugFailures {
    fn is_empty(&self) -> bool {
        !self.keyboard && !self.mouse
    }
}

impl fmt::Display for UnplugFailures {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match (self.keyboard, self.mouse) {
            (false, false) => formatter.write_str("devices"),
            (true, false) => formatter.write_str("keyboard"),
            (false, true) => formatter.write_str("mouse"),
            (true, true) => formatter.write_str("keyboard and the virtual mouse"),
        }
    }
}

fn wait_for_empty_bus() -> bool {
    let deadline = Instant::now() + REMOVAL_TIMEOUT;
    loop {
        if install::leftover_devices() == 0 {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        sleep(REMOVAL_POLL);
    }
}

fn open_within_timeout() -> Result<CoreConnection> {
    let deadline = Instant::now() + REOPEN_TIMEOUT;
    loop {
        match CoreConnection::open() {
            Ok(devices) => return Ok(devices),
            Err(error) if Instant::now() >= deadline => return Err(error),
            Err(_) => sleep(REMOVAL_POLL),
        }
    }
}

fn keep_trying<T>(mut plug: impl FnMut() -> Result<T>) -> Result<T> {
    let mut attempt = 1;
    loop {
        match plug() {
            Ok(value) => return Ok(value),
            Err(error) if attempt == PLUG_ATTEMPTS => return Err(error),
            Err(_) => {
                sleep(RETRY_PAUSE);
                attempt += 1;
            }
        }
    }
}

static SHUTTING_DOWN: AtomicBool = AtomicBool::new(false);

pub fn begin_shutdown() {
    SHUTTING_DOWN.store(true, Ordering::SeqCst);
}

fn is_shutting_down() -> bool {
    SHUTTING_DOWN.load(Ordering::SeqCst)
}

fn shutdown_error() -> Error {
    Error::Device("the program is closing".to_owned())
}

#[must_use]
pub fn is_running() -> bool {
    service::driver_running()
}

#[must_use]
pub fn is_elevated() -> bool {
    use std::mem::size_of;
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::Security::{
        GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation,
    };
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    let mut token = HANDLE::default();
    // SAFETY: the token is closed on every path that opened it, and the
    // structure Windows writes into is described with its real size.
    unsafe {
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return false;
        }
        let mut elevation = TOKEN_ELEVATION::default();
        let mut written = 0u32;
        let queried = GetTokenInformation(
            token,
            TokenElevation,
            Some(std::ptr::addr_of_mut!(elevation).cast()),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut written,
        )
        .is_ok();
        let _ = CloseHandle(token);
        queried && elevation.TokenIsElevated != 0
    }
}

pub(crate) fn optional_registry_entry<T>(
    result: windows::core::Result<T>,
) -> windows::core::Result<Option<T>> {
    use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, WIN32_ERROR};

    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) => match WIN32_ERROR::from_error(&error) {
            Some(ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND) => Ok(None),
            _ => Err(error),
        },
    }
}

pub(crate) fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

pub(crate) fn with_wide<T>(value: &str, f: impl FnOnce(windows::core::PCWSTR) -> T) -> T {
    let mut stack = [0u16; 64];
    let mut len = 0;
    for unit in value.encode_utf16() {
        if len + 1 >= stack.len() {
            let heap = wide(value);
            return f(windows::core::PCWSTR(heap.as_ptr()));
        }
        stack[len] = unit;
        len += 1;
    }
    stack[len] = 0;
    f(windows::core::PCWSTR(stack.as_ptr()))
}

pub(crate) fn eq_ascii_ignore_case_wide(units: &[u16], ascii: &str) -> bool {
    debug_assert!(ascii.is_ascii());
    units.len() == ascii.len()
        && units
            .iter()
            .zip(ascii.bytes())
            .all(|(&unit, expected)| unit <= 0x7F && (unit as u8).eq_ignore_ascii_case(&expected))
}
pub(crate) fn wide_path(path: &Path) -> Vec<u16> {
    path.as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

pub(crate) fn system32(program: &str) -> PathBuf {
    system_directory().join(program)
}

pub(crate) fn system_directory() -> &'static Path {
    static DIR: LazyLock<PathBuf> = LazyLock::new(read_system_directory);
    &DIR
}

fn read_system_directory() -> PathBuf {
    use std::os::windows::ffi::OsStringExt;
    use windows::Win32::Foundation::MAX_PATH;
    use windows::Win32::System::SystemInformation::GetSystemDirectoryW;

    let mut buffer = [0u16; MAX_PATH as usize];
    // SAFETY: the call is given the real length of the buffer and writes no
    // more than that.
    let written = unsafe { GetSystemDirectoryW(Some(&mut buffer)) } as usize;
    if written == 0 || written > buffer.len() {
        return PathBuf::from(r"C:\Windows\System32");
    }
    PathBuf::from(OsString::from_wide(&buffer[..written]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contention_is_not_a_closed_connection() {
        let busy = ConnectionState::from_probe(Err(IoctlError::Busy));
        assert_eq!(busy, ConnectionState::Busy);
        let closed = ConnectionState::from_probe(Ok(false));
        let open = ConnectionState::from_probe(Ok(true));
        assert_eq!(closed, ConnectionState::Closed);
        assert_eq!(open, ConnectionState::Open);
    }

    #[test]
    fn only_a_missing_registry_entry_counts_as_absent() {
        use windows::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND};

        let missing = optional_registry_entry::<()>(Err(ERROR_FILE_NOT_FOUND.into()));
        assert!(missing.unwrap().is_none());
        let denied = optional_registry_entry::<()>(Err(ERROR_ACCESS_DENIED.into()));
        assert_eq!(denied.unwrap_err().code(), ERROR_ACCESS_DENIED.to_hresult());
    }

    fn refused() -> Error {
        Error::Device("busy".to_owned())
    }

    #[test]
    fn wide_strings_are_null_terminated() {
        assert_eq!(wide("ab"), vec![0x61, 0x62, 0x00]);
        assert_eq!(wide(""), vec![0x00]);
    }

    #[test]
    fn windows_paths_preserve_unpaired_surrogates() {
        use std::os::windows::ffi::OsStringExt;

        let path = OsString::from_wide(&[0x0043, 0x003a, 0x005c, 0xd800]);
        assert_eq!(
            wide_path(Path::new(&path)),
            [0x0043, 0x003a, 0x005c, 0xd800, 0]
        );
    }

    #[test]
    fn a_failed_unplug_names_only_the_devices_that_stayed() {
        let both = UnplugFailures {
            keyboard: true,
            mouse: true,
        };
        let mouse = UnplugFailures {
            keyboard: false,
            mouse: true,
        };

        assert_eq!(both.to_string(), "keyboard and the virtual mouse");
        assert_eq!(mouse.to_string(), "mouse");
        assert!(UnplugFailures::default().is_empty());
    }

    #[test]
    fn a_plug_refused_while_the_bus_catches_up_is_asked_again() {
        let mut attempts = 0;
        let id = keep_trying(|| {
            attempts += 1;
            if attempts < 3 {
                Err(refused())
            } else {
                Ok(attempts)
            }
        });
        assert_eq!(id.ok(), Some(3));
    }

    #[test]
    fn utf16_ascii_case_insensitive_matching_ignores_case_and_rejects_non_ascii() {
        let upper: Vec<u16> = "LGHUB_AGENT.EXE".encode_utf16().collect();
        assert!(eq_ascii_ignore_case_wide(&upper, "lghub_agent.exe"));
        assert!(!eq_ascii_ignore_case_wide(&upper[..5], "lghub_agent.exe"));
        assert!(!eq_ascii_ignore_case_wide(&[0x212A], "k"));
        assert!(!eq_ascii_ignore_case_wide(&[0xD800], "a"));
    }
}
