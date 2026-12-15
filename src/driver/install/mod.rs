//! Installing and removing the driver package.

mod store;

use std::ffi::OsStr;
use std::path::Path;
use std::process::{Command, ExitStatus, Output, Stdio};
use std::sync::mpsc;
use std::thread::{sleep, spawn};
use std::time::{Duration, Instant};

use windows::Win32::Devices::DeviceAndDriverInstallation::{
    DICD_GENERATE_ID, DIF_REGISTERDEVICE, DIGCF_ALLCLASSES, DIGCF_PRESENT, HDEVINFO,
    INSTALLFLAG_FORCE, SETUP_DI_GET_CLASS_DEVS_FLAGS, SP_DEVINFO_DATA, SPDRP_HARDWAREID,
    SetupDiCallClassInstaller, SetupDiCreateDeviceInfoList, SetupDiCreateDeviceInfoW,
    SetupDiEnumDeviceInfo, SetupDiGetClassDevsW, SetupDiGetDeviceRegistryPropertyW,
    SetupDiRemoveDevice, SetupDiSetDeviceRegistryPropertyW, UpdateDriverForPlugAndPlayDevicesW,
};
use windows::core::{PCWSTR, w};

use crate::error::{Error, Result};

use super::device::DeviceInfoSet;
use super::{eq_ascii_ignore_case_wide, holders, process, service, system32, version, wide_path};

windows_string!(ROOT_HARDWARE_ID, ROOT_HARDWARE_ID_WIDE, r"root\LGHUBVirtualBus");
const SYSTEM_DEVICE_CLASS: windows::core::GUID =
    windows::core::GUID::from_u128(0x4d36_e97d_e325_11ce_bfc1_0800_2be1_0318);

const BUS_PACKAGE: &str = "logi_joy_bus_enum.inf";
const HID_PACKAGE: &str = "logi_joy_vir_hid.inf";

const INSTALLER: &str = "pnputil.exe";
const RESTART_TO_FINISH: i32 = 3010;
const INSTALLER_TIMEOUT: Duration = Duration::from_secs(60);
const STARTUP_TIMEOUT: Duration = Duration::from_secs(3);
const STARTUP_POLL: Duration = Duration::from_millis(50);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InstallOutcome {
    Completed,
    RestartRequired,
}

pub fn install(drivers: &Path) -> Result<()> {
    let outcome = add_packages(drivers)?;
    ensure_active_driver_matches(drivers, outcome)
}

fn add_packages(drivers: &Path) -> Result<InstallOutcome> {
    let mut outcome = InstallOutcome::Completed;
    for package in [BUS_PACKAGE, HID_PACKAGE] {
        let path = drivers.join(package);
        if !path.exists() {
            return Err(Error::Install(format!("{package} is missing")));
        }
        if add_package(&path)? == InstallOutcome::RestartRequired {
            outcome = InstallOutcome::RestartRequired;
        }
    }
    if bind_root_device(drivers)? == InstallOutcome::RestartRequired {
        outcome = InstallOutcome::RestartRequired;
    }
    if wait_for_driver() {
        return Ok(outcome);
    }
    service::start_all();
    if wait_for_driver() {
        Ok(outcome)
    } else {
        Err(Error::Install(
            "the driver was installed but did not start".to_owned(),
        ))
    }
}

pub fn ensure_active_driver_matches(drivers: &Path, outcome: InstallOutcome) -> Result<()> {
    if outcome == InstallOutcome::Completed {
        return Ok(());
    }
    match version::mismatch(drivers) {
        None => Ok(()),
        Some(mismatch) => Err(Error::RestartRequired(format!(
            "Windows keeps version {} of the Logitech driver loaded until the computer restarts, \
             and the {} this program speaks to cannot take over until then",
            mismatch.installed, mismatch.ours
        ))),
    }
}

pub fn replace(drivers: &Path) -> Result<()> {
    service::stop_all();
    let mut outcome = InstallOutcome::Completed;
    for published_name in published_driver_infs()? {
        if delete_package(&published_name, Removal::Replace)? == InstallOutcome::RestartRequired {
            outcome = InstallOutcome::RestartRequired;
        }
    }
    if add_packages(drivers)? == InstallOutcome::RestartRequired {
        outcome = InstallOutcome::RestartRequired;
    }
    ensure_active_driver_matches(drivers, outcome)
}

fn wait_for_driver() -> bool {
    let deadline = Instant::now() + STARTUP_TIMEOUT;
    loop {
        if service::driver_running() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        sleep(STARTUP_POLL);
    }
}

pub fn sanitize_root_devices(drivers: &Path) -> Result<()> {
    let root_count = count_devices(ROOT_HARDWARE_ID);
    let exists = if root_count > 1 {
        remove_root_device();
        root_device_exists()
    } else {
        root_count == 1
    };
    let _ = bind_root_device_with(drivers, exists)?;
    Ok(())
}

pub fn bind_root_device(drivers: &Path) -> Result<InstallOutcome> {
    bind_root_device_with(drivers, root_device_exists())
}

fn bind_root_device_with(drivers: &Path, exists: bool) -> Result<InstallOutcome> {
    if !exists {
        create_root_device()?;
    }
    let inf = wide_path(&drivers.join(BUS_PACKAGE));
    let mut reboot_required = windows::core::BOOL::from(false);
    // SAFETY: both strings are null terminated and outlive the call.
    unsafe {
        UpdateDriverForPlugAndPlayDevicesW(
            None,
            ROOT_HARDWARE_ID_WIDE,
            PCWSTR(inf.as_ptr()),
            INSTALLFLAG_FORCE,
            Some(&mut reboot_required),
        )
        .map_err(|error| Error::Install(format!("the driver could not be bound: {error}")))?;
    }
    if reboot_required.as_bool() {
        Ok(InstallOutcome::RestartRequired)
    } else {
        Ok(InstallOutcome::Completed)
    }
}

pub fn root_device_exists() -> bool {
    count_devices(ROOT_HARDWARE_ID) > 0
}

pub fn remove_root_device() -> usize {
    let mut removed = 0usize;
    for_each_device(
        Some(&SYSTEM_DEVICE_CLASS),
        w!("ROOT"),
        DIGCF_ALLCLASSES,
        |set, info| {
            if !has_hardware_id(set, info, ROOT_HARDWARE_ID) {
                return VisitStep::Next;
            }
            // SAFETY: `info` came from `set` in this enumeration.
            if unsafe { SetupDiRemoveDevice(set, info) }.as_bool() {
                removed += 1;
                VisitStep::Removed
            } else {
                VisitStep::Next
            }
        },
    );
    removed
}

// SPDRP_HARDWAREID is REG_MULTI_SZ: terminate both the ID and the list.
fn root_hardware_ids() -> [u16; ROOT_HARDWARE_ID.len() + 2] {
    let mut ids = [0; ROOT_HARDWARE_ID.len() + 2];
    for (slot, unit) in ids.iter_mut().zip(ROOT_HARDWARE_ID.encode_utf16()) {
        *slot = unit;
    }
    ids
}

fn create_root_device() -> Result<()> {
    let ids = root_hardware_ids();
    // SAFETY: the static name and property bytes outlive the calls, info belongs
    // to the set, and DeviceInfoSet destroys the set on every return path.
    unsafe {
        let set = DeviceInfoSet::new(
            SetupDiCreateDeviceInfoList(Some(&SYSTEM_DEVICE_CLASS), None)
                .map_err(|error| Error::Install(format!("device list: {error}")))?,
        );
        let mut info = SP_DEVINFO_DATA {
            cbSize: std::mem::size_of::<SP_DEVINFO_DATA>() as u32,
            ..Default::default()
        };
        SetupDiCreateDeviceInfoW(
            set.handle(),
            w!("LGHUBVirtualBus"),
            &SYSTEM_DEVICE_CLASS,
            PCWSTR::null(),
            None,
            DICD_GENERATE_ID,
            Some(&mut info),
        )
        .map_err(|error| Error::Install(format!("device node: {error}")))?;
        SetupDiSetDeviceRegistryPropertyW(
            set.handle(),
            &mut info,
            SPDRP_HARDWAREID,
            Some(bytemuck::cast_slice(&ids)),
        )
        .map_err(|error| Error::Install(format!("hardware id: {error}")))?;
        SetupDiCallClassInstaller(DIF_REGISTERDEVICE, set.handle(), Some(&info))
            .map_err(|error| Error::Install(format!("device registration: {error}")))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Leftovers {
    Count,
    Remove,
}

pub fn leftover_devices() -> usize {
    visit_leftover_devices(Leftovers::Count)
}

pub fn remove_leftover_devices() -> usize {
    visit_leftover_devices(Leftovers::Remove)
}

const MOUSE_HARDWARE_ID: &str = r"HID\VID_046D&PID_C231";
const KEYBOARD_HARDWARE_ID: &str = r"HID\VID_046D&PID_C232";
const VIRTUAL_MOUSE_HWID: &str = r"LGHUBDevice\VID_046D&PID_C231";
const VIRTUAL_KEYBOARD_HWID: &str = r"LGHUBDevice\VID_046D&PID_C232";

fn is_virtual_hid_device(set: HDEVINFO, info: &SP_DEVINFO_DATA) -> bool {
    has_any_hardware_id(
        set,
        info,
        &[
            MOUSE_HARDWARE_ID,
            KEYBOARD_HARDWARE_ID,
            VIRTUAL_MOUSE_HWID,
            VIRTUAL_KEYBOARD_HWID,
        ],
    )
}

fn visit_leftover_devices(action: Leftovers) -> usize {
    let mut found = 0usize;
    let scope = match action {
        Leftovers::Count => DIGCF_ALLCLASSES | DIGCF_PRESENT,
        Leftovers::Remove => DIGCF_ALLCLASSES,
    };
    for enumerator in [w!("HID"), w!("LGHUBDEVICE")] {
        for_each_device(None, enumerator, scope, |set, info| {
            if !is_virtual_hid_device(set, info) {
                return VisitStep::Next;
            }
            match action {
                Leftovers::Count => {
                    found += 1;
                    VisitStep::Next
                }
                Leftovers::Remove => {
                    // SAFETY: `info` came from `set` in this enumeration.
                    if unsafe { SetupDiRemoveDevice(set, info) }.as_bool() {
                        found += 1;
                        VisitStep::Removed
                    } else {
                        VisitStep::Next
                    }
                }
            }
        });
    }
    found
}

pub fn uninstall() -> Result<()> {
    service::stop_all();
    let published = published_driver_infs()?;
    if published.is_empty() {
        return Err(Error::Uninstall(
            "the driver is not present in the driver store".to_owned(),
        ));
    }
    for published_name in published {
        delete_package(&published_name, Removal::Uninstall)?;
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum Removal {
    Replace,
    Uninstall,
}

fn delete_package(name: &str, reason: Removal) -> Result<InstallOutcome> {
    let output = pnputil(["/delete-driver", name, "/uninstall", "/force"])?;
    package_outcome(output.status).map_err(|code| {
        let holders = format_open_holders();
        match reason {
            Removal::Replace => Error::Install(format!(
                "{name} could not be replaced (code {code}){holders}"
            )),
            Removal::Uninstall => Error::Uninstall(format!(
                "{name} could not be removed (code {code}){holders}"
            )),
        }
    })
}

fn format_open_holders() -> String {
    append_open_holders(&holders::of(&version::installed_binaries()))
}

fn append_open_holders(holders: &[String]) -> String {
    if holders.is_empty() {
        String::new()
    } else {
        format!("; the driver files are held by {}", holders.join(", "))
    }
}

fn published_driver_infs() -> Result<Vec<String>> {
    let from_database: Vec<String> = [BUS_PACKAGE, HID_PACKAGE]
        .into_iter()
        .flat_map(store::published_names)
        .collect();
    if !from_database.is_empty() {
        return Ok(from_database);
    }
    Ok(installed_packages()?
        .into_iter()
        .filter(Package::is_logitech_package)
        .map(|package| package.published_name)
        .collect())
}

fn add_package(path: &Path) -> Result<InstallOutcome> {
    let output = pnputil([
        OsStr::new("/add-driver"),
        path.as_os_str(),
        OsStr::new("/install"),
    ])?;
    package_outcome(output.status).map_err(|code| {
        Error::Install(format!(
            "the package could not be added to the system (code {code})"
        ))
    })
}

fn package_outcome(status: ExitStatus) -> std::result::Result<InstallOutcome, i32> {
    match status.code().unwrap_or(-1) {
        0 => Ok(InstallOutcome::Completed),
        RESTART_TO_FINISH => Ok(InstallOutcome::RestartRequired),
        code => Err(code),
    }
}

fn pnputil<const N: usize>(arguments: [impl AsRef<OsStr>; N]) -> Result<Output> {
    let child = Command::new(system32(INSTALLER))
        .args(arguments)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| {
            Error::Install(format!("the system installer could not be run: {error}"))
        })?;
    let id = child.id();
    let (sender, receiver) = mpsc::channel();
    let _reader = spawn(move || {
        let _ = sender.send(child.wait_with_output());
    });
    match receiver.recv_timeout(INSTALLER_TIMEOUT) {
        Ok(Ok(output)) => Ok(output),
        Ok(Err(error)) => Err(Error::Install(format!(
            "the system installer could not be run: {error}"
        ))),
        Err(_) => {
            process::terminate_matching_name(id, |name| eq_ascii_ignore_case_wide(name, INSTALLER));
            Err(Error::Install(format!(
                "the system installer did not finish within {} seconds",
                INSTALLER_TIMEOUT.as_secs()
            )))
        }
    }
}

fn installed_packages() -> Result<Vec<Package>> {
    let output = pnputil(["/enum-drivers"])?;
    listed_packages(&output)
}

fn listed_packages(output: &Output) -> Result<Vec<Package>> {
    if !output.status.success() {
        return Err(Error::PackageList(output.status));
    }
    Ok(parse_packages(&String::from_utf8_lossy(&output.stdout)))
}

#[derive(Debug, PartialEq, Eq)]
struct Package {
    published_name: String,
    original_name: String,
    provider: String,
}

impl Package {
    fn is_logitech_package(&self) -> bool {
        [BUS_PACKAGE, HID_PACKAGE]
            .into_iter()
            .any(|package| self.original_name.eq_ignore_ascii_case(package))
            && self.provider.contains("Logi")
    }
}

fn parse_packages(listing: &str) -> Vec<Package> {
    let mut packages = Vec::new();
    let mut values: Vec<&str> = Vec::new();
    for line in listing.lines() {
        let line = line.trim();
        if line.is_empty() {
            packages.extend(package_from(&values));
            values.clear();
            continue;
        }
        let Some((_, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        if values.is_empty() && !value.ends_with(".inf") {
            continue;
        }
        values.push(value);
    }
    packages.extend(package_from(&values));
    packages
}

fn package_from(values: &[&str]) -> Option<Package> {
    let [published_name, original_name, provider, ..] = values else {
        return None;
    };
    Some(Package {
        published_name: (*published_name).to_owned(),
        original_name: (*original_name).to_owned(),
        provider: (*provider).to_owned(),
    })
}

fn has_hardware_id(set: HDEVINFO, info: &SP_DEVINFO_DATA, target: &str) -> bool {
    has_any_hardware_id(set, info, &[target])
}

fn has_any_hardware_id(set: HDEVINFO, info: &SP_DEVINFO_DATA, targets: &[&str]) -> bool {
    let mut buffer = [0u16; 512];
    let mut size = 0u32;
    // SAFETY: the buffer is owned by us, and info is a valid pointer from
    // SetupDiEnumDeviceInfo.
    let ok = unsafe {
        SetupDiGetDeviceRegistryPropertyW(
            set,
            info,
            SPDRP_HARDWAREID,
            None,
            Some(bytemuck::cast_slice_mut(&mut buffer)),
            Some(&mut size),
        )
    };
    if ok.is_err() || size == 0 {
        return false;
    }
    let unit_count = (size as usize / 2).min(buffer.len());
    multi_sz_matches(&buffer[..unit_count], targets)
}

fn multi_sz_matches(units: &[u16], targets: &[&str]) -> bool {
    units
        .split(|&unit| unit == 0)
        .filter(|slice| !slice.is_empty())
        .any(|slice| {
            targets
                .iter()
                .any(|target| eq_ascii_ignore_case_wide(slice, target))
        })
}

fn count_devices(hardware_id: &str) -> usize {
    let mut found = 0usize;
    for_each_device(
        Some(&SYSTEM_DEVICE_CLASS),
        w!("ROOT"),
        DIGCF_PRESENT,
        |set, info| {
            if has_hardware_id(set, info, hardware_id) {
                found += 1;
            }
            VisitStep::Next
        },
    );
    found
}

enum VisitStep {
    Next,
    Removed,
}

fn for_each_device(
    class: Option<&windows::core::GUID>,
    enumerator: PCWSTR,
    flags: SETUP_DI_GET_CLASS_DEVS_FLAGS,
    mut visit: impl FnMut(HDEVINFO, &mut SP_DEVINFO_DATA) -> VisitStep,
) {
    // SAFETY: all callers pass static w! literals. The class reference lives
    // through the call and DeviceInfoSet owns the returned set.
    let Ok(set) = (unsafe {
        SetupDiGetClassDevsW(class.map(std::ptr::from_ref), enumerator, None, flags)
    }) else {
        return;
    };
    let set = DeviceInfoSet::new(set);
    let mut index = 0;
    loop {
        let mut info = SP_DEVINFO_DATA {
            cbSize: std::mem::size_of::<SP_DEVINFO_DATA>() as u32,
            ..Default::default()
        };
        // SAFETY: `set.handle()` is valid and `info.cbSize` is initialized above.
        if unsafe { SetupDiEnumDeviceInfo(set.handle(), index, &mut info) }.is_err() {
            break;
        }
        if matches!(visit(set.handle(), &mut info), VisitStep::Next) {
            index += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::windows::process::ExitStatusExt;

    const LISTING: &str = "Microsoft PnP Utility\n\nPublished Name:     oem49.inf\nOriginal Name:      logi_joy_bus_enum.inf\nProvider Name:      Logitech\nClass Name:         System devices\nDriver Version:     09/02/2022 2022.3.0.2\n\nPublished Name:     oem50.inf\nOriginal Name:      logi_joy_vir_hid.inf\nProvider Name:      Logitech\nClass Name:         HIDClass\n\nPublished Name:     oem12.inf\nOriginal Name:      nvidia_display.inf\nProvider Name:      NVIDIA\nClass Name:         Display\n";

    fn published_names(listing: &str) -> Vec<String> {
        parse_packages(listing)
            .into_iter()
            .filter(Package::is_logitech_package)
            .map(|package| package.published_name)
            .collect()
    }

    #[test]
    fn a_package_can_require_a_restart_without_failing() {
        let completed = package_outcome(ExitStatus::from_raw(0));
        let pending = package_outcome(ExitStatus::from_raw(3010));
        let failed = package_outcome(ExitStatus::from_raw(5));

        assert_eq!(completed, Ok(InstallOutcome::Completed));
        assert_eq!(pending, Ok(InstallOutcome::RestartRequired));
        assert_eq!(failed, Err(5));
    }

    #[test]
    fn a_failed_enumeration_cannot_supply_packages_for_removal() {
        let output = Output {
            status: ExitStatus::from_raw(1),
            stdout: LISTING.as_bytes().to_vec(),
            stderr: Vec::new(),
        };
        assert!(matches!(
            listed_packages(&output),
            Err(Error::PackageList(_))
        ));
    }

    #[test]
    fn every_record_in_the_listing_is_read() {
        let packages = parse_packages(LISTING);
        assert_eq!(packages.len(), 3);
        assert_eq!(packages[0].published_name, "oem49.inf");
        assert_eq!(packages[1].original_name, "logi_joy_vir_hid.inf");
        assert_eq!(packages[2].provider, "NVIDIA");
    }

    #[test]
    fn only_our_two_packages_are_claimed_as_ours() {
        assert_eq!(published_names(LISTING), ["oem49.inf", "oem50.inf"]);
    }

    #[test]
    fn an_installation_that_finished_now_is_not_waiting_on_a_restart() {
        let answer = ensure_active_driver_matches(
            Path::new(r"Z:\no\such\folder"),
            InstallOutcome::Completed,
        );
        assert!(answer.is_ok());
    }

    #[test]
    fn a_deferred_installation_with_nothing_to_compare_carries_on() {
        let answer = ensure_active_driver_matches(
            Path::new(r"Z:\no\such\folder"),
            InstallOutcome::RestartRequired,
        );
        assert!(answer.is_ok());
    }

    #[test]
    fn the_root_hardware_id_property_terminates_both_the_id_and_the_list() {
        let expected: Vec<_> = "root\\LGHUBVirtualBus\0\0".encode_utf16().collect();
        assert_eq!(root_hardware_ids().as_slice(), expected);
    }

    #[test]
    fn multi_sz_hardware_id_matching_skips_empty_entries_and_ignores_case() {
        let mut units: Vec<u16> = "\0hid\\vid_046d&pid_c231\0LGHUBDevice\\Other\0\0"
            .encode_utf16()
            .collect();
        assert!(multi_sz_matches(&units, &[MOUSE_HARDWARE_ID]));
        assert!(!multi_sz_matches(&units, &[KEYBOARD_HARDWARE_ID]));

        units.clear();
        assert!(!multi_sz_matches(&units, &[MOUSE_HARDWARE_ID]));
    }
}
