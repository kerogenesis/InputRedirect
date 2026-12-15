//! Finding our packages in the driver store without reading any text.

use windows_registry::LOCAL_MACHINE;

/// The driver database's index of published .inf files.
const DRIVER_INF_FILES: &str = r"SYSTEM\DriverDatabase\DriverInfFiles";

/// Names the copy of a package that Windows is actually using.
const ACTIVE: &str = "Active";

/// Every name `package` is published under in the driver store, such as
/// `oem49.inf`.
#[must_use]
pub fn published_names(package: &str) -> Vec<String> {
    let path = format!(r"{DRIVER_INF_FILES}\{package}");
    let Ok(key) = LOCAL_MACHINE.options().read().wow64_64().open(path) else {
        return Vec::new();
    };
    let mut names = Vec::new();
    for name in ["", ACTIVE] {
        if let Ok(value) = key.get_value(name) {
            names.extend(decode_names(value.as_wide()));
        }
    }
    names.retain(|name| !name.is_empty());
    names.sort_unstable();
    names.dedup();
    names
}

// Both single and multi-string values can lack their final terminator.
fn decode_names(units: &[u16]) -> impl Iterator<Item = String> {
    units
        .split(|unit| *unit == 0)
        .filter(|name| !name.is_empty())
        .map(String::from_utf16_lossy)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_entries_and_invalid_utf16_do_not_hide_other_names() {
        let mut units: Vec<_> = "\0oem49.inf\0\0".encode_utf16().collect();
        units.extend([0xD800, 0]);
        units.extend("oem50.inf".encode_utf16());

        let names: Vec<_> = decode_names(&units).collect();
        assert_eq!(names, ["oem49.inf", "\u{FFFD}", "oem50.inf"]);
    }

    #[test]
    fn a_package_that_was_never_installed_has_no_published_names() {
        assert_eq!(
            published_names("input_redirect_no_such_package.inf"),
            [] as [String; 0]
        );
    }

    #[test]
    fn a_nonsense_package_name_finds_nothing_instead_of_wandering_off() {
        for package in ["", "..", r"..\..\SYSTEM", "logi_joy_bus_enum"] {
            assert!(published_names(package).is_empty(), "{package:?}");
        }
    }
}
