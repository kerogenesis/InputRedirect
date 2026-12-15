//! Which build of the Logitech driver is on the machine.
//!
//! The request layout, the codes and the answer were read out of one build. A
//! request it does not understand is answered with "invalid parameter", which is
//! what a merely taken product id also gets, so the two cannot be told apart
//! from the outside: the version is compared beforehand instead.

use std::ffi::c_void;
use std::fmt;
use std::mem::size_of;
use std::path::{Path, PathBuf};

use windows::Win32::Storage::FileSystem::{
    GetFileVersionInfoSizeW, GetFileVersionInfoW, VS_FIXEDFILEINFO, VerQueryValueW,
};
use windows::core::{PCWSTR, w};

use super::{system_directory, wide_path};

/// The three binaries the package installs. `logi_joy_xlcore.sys` is the one
/// every request goes through, so the protocol depends on its build too.
const BINARIES: [&str; 3] = [
    "logi_joy_bus_enum.sys",
    "logi_joy_xlcore.sys",
    "logi_joy_vir_hid.sys",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VersionMismatch {
    pub installed: Version,
    pub bundled: Version,
}

/// The first installed binary whose version differs, with both versions.
///
/// The packages are replaced together, so one is enough. A binary that is
/// missing, or whose version cannot be read, is not a mismatch: there is nothing
/// to compare against, and reinstalling on a guess would be worse.
pub fn mismatch(bundled: &Path) -> Option<VersionMismatch> {
    BINARIES.into_iter().find_map(|name| {
        let installed = Version::of(&installed_path(name))?;
        let ours = Version::of(&bundled.join(name))?;

        (installed != ours).then_some(VersionMismatch { installed, bundled: ours })
    })
}

/// Where the loaded copies of the three binaries are: the files a failed removal
/// is about, and what the holder report is asked about.
pub fn installed_binaries() -> Vec<PathBuf> {
    BINARIES.into_iter().map(installed_path).collect()
}

/// Where Windows keeps the copy of a driver binary it loads.
fn installed_path(name: &str) -> PathBuf {
    system_directory().join("drivers").join(name)
}

/// The four numbers Windows shows as the file version of a driver.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Version {
    parts: [u16; 4],
}

impl Version {
    /// The version of a file, or none when it is missing or carries no version.
    fn of(file: &Path) -> Option<Self> {
        let path = wide_path(file);

        // The length Windows reports back is in bytes, and it is taken in bytes
        // here as well: what is behind the pointer is only a version block if
        // there is a whole one of them there.
        let expected = size_of::<VS_FIXEDFILEINFO>() as u32;

        // SAFETY: the block is sized by the call above and outlives every read
        // from it; the pointer the query hands back points inside that block,
        // and its length is checked before it is read through.
        unsafe {
            let size = GetFileVersionInfoSizeW(PCWSTR(path.as_ptr()), None);
            if size == 0 {
                return None;
            }

            let mut block = vec![0u8; size as usize];
            GetFileVersionInfoW(PCWSTR(path.as_ptr()), None, size, block.as_mut_ptr().cast())
                .ok()?;

            let mut fixed: *mut c_void = std::ptr::null_mut();
            let mut length = 0u32;
            let found = VerQueryValueW(
                block.as_ptr().cast(),
                w!(r"\"),
                &mut fixed,
                &mut length,
            );

            if !found.as_bool() || fixed.is_null() || length < expected {
                return None;
            }

            let info: VS_FIXEDFILEINFO = std::ptr::read_unaligned(fixed.cast());

            Some(Self::from_words(info.dwFileVersionMS, info.dwFileVersionLS))
        }
    }

    /// The version arrives as two words, each holding two of the four numbers.
    pub fn from_words(most: u32, least: u32) -> Self {
        Self {
            parts: [
                (most >> 16) as u16,
                (most & 0xffff) as u16,
                (least >> 16) as u16,
                (least & 0xffff) as u16,
            ],
        }
    }
}

impl fmt::Display for Version {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let [major, minor, build, revision] = self.parts;

        write!(formatter, "{major}.{minor}.{build}.{revision}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OURS: (u32, u32) = (0x07e5_0001, 0x0555_0000);

    #[test]
    fn a_version_reads_the_way_the_driver_package_writes_it() {
        let version = Version::from_words(OURS.0, OURS.1);

        assert_eq!(version.to_string(), "2021.1.1365.0");
    }

    #[test]
    fn two_builds_that_differ_in_any_one_number_are_not_the_same_build() {
        let ours = Version::from_words(OURS.0, OURS.1);

        assert_eq!(ours, Version::from_words(OURS.0, OURS.1));
        assert_ne!(ours, Version::from_words(OURS.0, 0x0555_0001));
        assert_ne!(ours, Version::from_words(0x07e8_0001, OURS.1));
    }

    #[test]
    fn the_replacement_message_distinguishes_the_installed_and_bundled_versions() {
        let mismatch = VersionMismatch {
            installed: Version::from_words(0x07e8_0001, 0),
            bundled: Version::from_words(OURS.0, OURS.1),
        };

        let message = crate::driver::Step::ReplacingDriver(mismatch).to_string();
        assert!(message.contains("version 2024.1.0.0, with the 2021.1.1365.0"));
    }

    #[test]
    fn the_loaded_copy_is_looked_for_where_windows_keeps_it() {
        let path = installed_path("logi_joy_xlcore.sys");

        assert!(path.is_absolute());
        assert!(path.ends_with(Path::new("drivers").join("logi_joy_xlcore.sys")));
    }

    #[test]
    fn every_binary_of_the_package_is_looked_for() {
        let installed = installed_binaries();

        assert_eq!(installed.len(), BINARIES.len());
        assert!(installed.iter().all(|path| path.is_absolute()));
    }

    #[test]
    fn a_version_that_cannot_be_read_is_not_a_reason_to_reinstall() {
        assert!(mismatch(Path::new(r"Z:\no\such\folder")).is_none());
    }
}
