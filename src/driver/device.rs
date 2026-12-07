//! Finding the driver on the system and holding the handles to it.

use std::thread::sleep;
use std::time::Duration;

use windows::Wdk::Foundation::OBJECT_ATTRIBUTES;
use windows::Wdk::Storage::FileSystem::{
    NTCREATEFILE_CREATE_DISPOSITION, NTCREATEFILE_CREATE_OPTIONS, NtCreateFile,
};
use windows::Win32::Devices::DeviceAndDriverInstallation::{
    DIGCF_DEVICEINTERFACE, DIGCF_PRESENT, HDEVINFO, SP_DEVICE_INTERFACE_DATA,
    SP_DEVICE_INTERFACE_DETAIL_DATA_W, SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInterfaces,
    SetupDiGetClassDevsW, SetupDiGetDeviceInterfaceDetailW,
};
use windows::Win32::Foundation::{CloseHandle, HANDLE, UNICODE_STRING};
use windows::Win32::Storage::FileSystem::{
    FILE_ACCESS_RIGHTS, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_MODE,
};
use windows::Win32::System::IO::IO_STATUS_BLOCK;
use windows::core::{GUID, PCWSTR};

use crate::error::{Error, Result};
use crate::hid::{KeyboardReport, MouseReport};

use super::ioctl::{self, DeviceKind, IoctlError};
use super::wide;

/// Published by the core driver: the endpoint every request goes through.
const CORE_INTERFACE: GUID = GUID::from_u128(0x1abc_05c0_c378_41b9_9cef_df1a_ba82_b015);

/// How long plug and play is given to enumerate a new child device.
const PLUG_SETTLE: Duration = Duration::from_millis(200);

pub(crate) struct DeviceInfoSet(pub(crate) HDEVINFO);

impl DeviceInfoSet {
    pub(crate) fn new(set: HDEVINFO) -> Self {
        Self(set)
    }

    pub(crate) fn handle(&self) -> HDEVINFO {
        self.0
    }
}

impl Drop for DeviceInfoSet {
    fn drop(&mut self) {
        // SAFETY: the set came from SetupDi and is destroyed exactly once.
        unsafe {
            let _ = SetupDiDestroyDeviceInfoList(self.0);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VirtualDeviceId(u32);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RepeatError {
    NothingSent,
    ReleasedBeforeFailure,
}

pub struct CoreConnection {
    core: Option<HANDLE>,
}

// SAFETY: the handle is an opaque kernel handle rather than a pointer into this
// process, so nothing in this type is tied to the thread that opened it.
unsafe impl Send for CoreConnection {}

// SAFETY: the driver serialises the requests it receives, and every method here
// takes the connection by shared reference and mutates nothing behind it.
unsafe impl Sync for CoreConnection {}

impl CoreConnection {
    pub fn open() -> Result<Self> {
        for index in 0..=4 {
            let path =
                format!(r"\??\ROOT#SYSTEM#{index:04}#{{1abc05c0-c378-41b9-9cef-df1aba82b015}}");
            if let Some(core) = open_native(&path) {
                return Ok(Self { core: Some(core) });
            }
        }

        interface_paths(&CORE_INTERFACE)
            .iter()
            .find_map(|path| open_native(path))
            .map(|core| Self { core: Some(core) })
            .ok_or_else(|| {
                Error::Device(
                    "the driver is installed but its device could not be opened".to_owned(),
                )
            })
    }

    #[must_use]
    pub fn is_open(&self) -> bool {
        self.core.is_some()
    }

    pub fn close(&mut self) {
        if let Some(handle) = self.core.take() {
            // SAFETY: the handle came from NtCreateFile and is closed once.
            unsafe {
                let _ = CloseHandle(handle);
            }
        }
    }

    fn handle(&self) -> std::result::Result<HANDLE, IoctlError> {
        self.core.ok_or(IoctlError::Closed)
    }

    pub fn plug_keyboard(&self) -> Result<VirtualDeviceId> {
        self.plug(DeviceKind::Keyboard)
    }

    pub fn plug_mouse(&self) -> Result<VirtualDeviceId> {
        self.plug(DeviceKind::Mouse)
    }

    fn plug(&self, kind: DeviceKind) -> Result<VirtualDeviceId> {
        let handle = self.handle()?;
        let mut payload = ioctl::plug_payload(kind);
        ioctl::send(handle, ioctl::PLUG_DEVICE, &mut payload, true).map_err(|error| {
            Error::VirtualDevice {
                device: kind.label(),
                reason: error.to_string(),
            }
        })?;
        sleep(PLUG_SETTLE);
        Ok(VirtualDeviceId(ioctl::plugged_device_id(&payload)))
    }

    pub fn unplug(&self, id: VirtualDeviceId) -> Result<()> {
        if id.0 == 0 {
            return Err(Error::Device(
                "the driver never said which device it created".to_owned(),
            ));
        }
        let handle = self.handle()?;
        let mut request = ioctl::UnplugRequest::new(id.0).as_bytes();
        Ok(ioctl::send(
            handle,
            ioctl::UNPLUG_DEVICE,
            &mut request,
            true,
        )?)
    }

    pub fn send_keyboard(&self, report: KeyboardReport) -> std::result::Result<(), IoctlError> {
        let mut bytes = report.to_bytes();
        ioctl::send(self.handle()?, ioctl::SEND_KEYBOARD, &mut bytes, false)
    }

    pub fn send_keyboard_repeat(
        &self,
        release: KeyboardReport,
        press: KeyboardReport,
    ) -> std::result::Result<(), RepeatError> {
        let handle = self.handle().map_err(|_| RepeatError::NothingSent)?;
        let mut release_bytes = release.to_bytes();
        if ioctl::send(handle, ioctl::SEND_KEYBOARD, &mut release_bytes, false).is_err() {
            return Err(RepeatError::NothingSent);
        }
        let mut press_bytes = press.to_bytes();
        if ioctl::send(handle, ioctl::SEND_KEYBOARD, &mut press_bytes, false).is_err() {
            return Err(RepeatError::ReleasedBeforeFailure);
        }
        Ok(())
    }

    pub fn send_mouse(&self, report: MouseReport) -> std::result::Result<(), IoctlError> {
        let mut bytes = report.to_bytes();
        ioctl::send(self.handle()?, ioctl::SEND_MOUSE, &mut bytes, false)
    }
}

impl Drop for CoreConnection {
    fn drop(&mut self) {
        self.close();
    }
}

const DEVICE_ACCESS: FILE_ACCESS_RIGHTS = FILE_ACCESS_RIGHTS(0x4010_0000);
const NORMAL_ATTRIBUTES: FILE_FLAGS_AND_ATTRIBUTES = FILE_FLAGS_AND_ATTRIBUTES(0x80);
const SHARE_READ_WRITE: FILE_SHARE_MODE = FILE_SHARE_MODE(3);
const OPEN_EXISTING: NTCREATEFILE_CREATE_DISPOSITION = NTCREATEFILE_CREATE_DISPOSITION(1);
const SYNCHRONOUS_DEVICE: NTCREATEFILE_CREATE_OPTIONS = NTCREATEFILE_CREATE_OPTIONS(0x60);

fn open_native(path: &str) -> Option<HANDLE> {
    let mut path = wide(path);
    let length = ((path.len() - 1) * 2) as u16;
    let mut name = UNICODE_STRING {
        Length: length,
        MaximumLength: length + 2,
        Buffer: windows::core::PWSTR(path.as_mut_ptr()),
    };
    let attributes = OBJECT_ATTRIBUTES {
        Length: std::mem::size_of::<OBJECT_ATTRIBUTES>() as u32,
        ObjectName: &mut name,
        Attributes: windows::Win32::Foundation::OBJECT_ATTRIBUTE_FLAGS(0x40),
        ..Default::default()
    };
    let mut handle = HANDLE::default();
    let mut status_block = IO_STATUS_BLOCK::default();
    // SAFETY: every pointer handed over lives until the call returns, and the
    // handle is only used when the call reports success.
    let status = unsafe {
        NtCreateFile(
            &mut handle,
            DEVICE_ACCESS,
            &attributes,
            &mut status_block,
            None,
            NORMAL_ATTRIBUTES,
            SHARE_READ_WRITE,
            OPEN_EXISTING,
            SYNCHRONOUS_DEVICE,
            None,
            0,
        )
    };
    status.is_ok().then_some(handle)
}

fn interface_paths(interface: &GUID) -> Vec<String> {
    let mut paths = Vec::new();
    // SAFETY: `interface` is a valid GUID pointer; `DeviceInfoSet` destroys `set` on exit.
    let Ok(set) = (unsafe {
        SetupDiGetClassDevsW(
            Some(interface),
            PCWSTR::null(),
            None,
            DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
        )
    }) else {
        return paths;
    };
    let set = DeviceInfoSet::new(set);

    let mut index = 0;
    loop {
        let mut data = SP_DEVICE_INTERFACE_DATA {
            cbSize: std::mem::size_of::<SP_DEVICE_INTERFACE_DATA>() as u32,
            ..Default::default()
        };
        // SAFETY: `set.handle()` is valid and `data.cbSize` is initialized above.
        if unsafe { SetupDiEnumDeviceInterfaces(set.handle(), None, interface, index, &mut data) }
            .is_err()
        {
            break;
        }
        index += 1;
        if let Some(path) = interface_device_path(set.handle(), &data) {
            paths.push(path);
        }
    }
    paths
}

fn interface_device_path(set: HDEVINFO, data: &SP_DEVICE_INTERFACE_DATA) -> Option<String> {
    let header_size = std::mem::size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>();
    let mut needed = 0;
    // SAFETY: passing `None` with length 0 queries the required buffer size into `needed`.
    unsafe {
        let _ = SetupDiGetDeviceInterfaceDetailW(set, data, None, 0, Some(&mut needed), None);
    }
    if (needed as usize) < header_size {
        return None;
    }

    let mut buffer = vec![0u32; (needed as usize).div_ceil(4)];
    let detail = buffer
        .as_mut_ptr()
        .cast::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>();
    // SAFETY: `buffer` has at least `header_size` bytes (`needed >= header_size`)
    // and 4-byte `u32` alignment, matching `SP_DEVICE_INTERFACE_DETAIL_DATA_W`;
    // SetupDi writes at most `needed` bytes into it.
    unsafe {
        (*detail).cbSize = header_size as u32;
        SetupDiGetDeviceInterfaceDetailW(set, data, Some(detail), needed, None, None).ok()?;
    }

    decode_interface_detail(&buffer, needed as usize)
}

fn decode_interface_detail(buffer: &[u32], needed: usize) -> Option<String> {
    if needed < std::mem::size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() {
        return None;
    }
    let unit_offset = std::mem::offset_of!(SP_DEVICE_INTERFACE_DETAIL_DATA_W, DevicePath) / 2;
    let units = bytemuck::cast_slice::<u32, u16>(buffer);
    let unit_end = (needed / 2).min(units.len());
    let path_units = units.get(unit_offset..unit_end)?;
    let nul_pos = path_units
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(path_units.len());
    let text = String::from_utf16(&path_units[..nul_pos]).ok()?;
    (!text.is_empty()).then(|| to_native_path(&text))
}

fn to_native_path(path: &str) -> String {
    match path.strip_prefix(r"\\?\") {
        Some(rest) => format!(r"\??\{rest}"),
        None => path.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interface_detail_decoding_reads_device_path_within_reported_size() {
        let path = r"\\?\root#system#0000#{1abc05c0-c378-41b9-9cef-df1aba82b015}";
        let header_size = std::mem::size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>();
        let offset = std::mem::offset_of!(SP_DEVICE_INTERFACE_DETAIL_DATA_W, DevicePath);
        let utf16: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
        let needed = offset + utf16.len() * 2;
        assert!(needed >= header_size);

        let mut buffer = vec![0u32; needed.div_ceil(4)];
        buffer[0] = header_size as u32;
        let units = bytemuck::cast_slice_mut::<u32, u16>(&mut buffer);
        units[offset / 2..offset / 2 + utf16.len()].copy_from_slice(&utf16);

        assert_eq!(
            decode_interface_detail(&buffer, needed).as_deref(),
            Some(r"\??\root#system#0000#{1abc05c0-c378-41b9-9cef-df1aba82b015}")
        );
        assert_eq!(decode_interface_detail(&buffer[..1], 4), None);
        assert_eq!(decode_interface_detail(&buffer[..1], 2), None);
        assert_eq!(
            decode_interface_detail(&[header_size as u32, 0], header_size),
            None
        );
    }
}
