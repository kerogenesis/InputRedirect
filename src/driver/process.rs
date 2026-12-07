//! The two things this program needs to know about other processes: which of
//! them are running, and how to close one.
//!
//! Whose processes are worth closing is decided by the modules that ask.

use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE,
    QueryFullProcessImageNameW, TerminateProcess,
};
use windows::core::PWSTR;

/// Long enough for any path Windows will hand back, including the long ones.
const LONGEST_PATH: usize = 1024;

/// A handle that is closed when it goes out of scope.
///
/// Used for both the process listing and the processes it names, so no path
/// out of the functions below can leave a kernel handle behind.
struct OwnedHandle(HANDLE);

impl OwnedHandle {
    fn get(&self) -> HANDLE {
        self.0
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        // SAFETY: the handle came from Windows and is closed exactly once.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

/// Returns true if any running process file name satisfies `wanted` without allocating.
pub fn any_wide(wanted: impl Fn(&[u16]) -> bool) -> bool {
    let mut matched = false;
    for_each_process(|entry| {
        if wanted(wide_name_of(entry)) {
            matched = true;
            return false;
        }
        true
    });
    matched
}

/// The ids of the running processes whose file name `wanted` accepts.
pub fn ids_of_wide(wanted: impl Fn(&[u16]) -> bool) -> Vec<u32> {
    let mut found = Vec::new();
    for_each_process(|entry| {
        if wanted(wide_name_of(entry)) {
            found.push(entry.th32ProcessID);
        }
        true
    });
    found
}

#[cfg(test)]
pub fn ids_of(wanted: impl Fn(&str) -> bool) -> Vec<u32> {
    ids_of_wide(|units| wanted(&String::from_utf16_lossy(units)))
}

fn for_each_process(mut visit: impl FnMut(&PROCESSENTRY32W) -> bool) {
    // SAFETY: the entry is given its real size before Windows is asked to fill
    // it in, and the snapshot outlives every call that reads from it.
    unsafe {
        let Ok(snapshot) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return;
        };
        let snapshot = OwnedHandle(snapshot);

        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };

        let mut listed = Process32FirstW(snapshot.get(), &mut entry).is_ok();
        while listed {
            if !visit(&entry) {
                break;
            }
            listed = Process32NextW(snapshot.get(), &mut entry).is_ok();
        }
    }
}

/// Closes a process, but only if its image name is still one `wanted` accepts.
///
/// The id alone is not evidence of what a process is. Windows hands ids out
/// again as soon as they are free, and every caller here listed the process
/// some time before deciding to close it - the watchdog does so about once a
/// second for as long as the program runs. Between the listing and the call the
/// process can exit and its id be given to something else, which this program
/// would then close while running as an administrator.
///
/// The name is therefore read back from the very handle that is about to be
/// used, not from the id: the handle keeps the process it named, so nothing can
/// change between the question and the answer.
///
/// A process that has already gone, or one we are not allowed to close, is not
/// reported: either way it is not in the way any more.
pub fn terminate_wide(process: u32, wanted: impl Fn(&[u16]) -> bool) {
    // SAFETY: the handle is owned by the guard below and closed with it.
    let opened = unsafe {
        OpenProcess(
            PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION,
            false,
            process,
        )
    };

    let Ok(handle) = opened else {
        return;
    };
    let handle = OwnedHandle(handle);

    let mut buffer = [0u16; LONGEST_PATH];
    if image_name_slice(handle.get(), &mut buffer).is_some_and(wanted) {
        // SAFETY: the handle names the process whose image was just read.
        unsafe {
            let _ = TerminateProcess(handle.get(), 0);
        }
    }
}

#[cfg(test)]
pub fn terminate(process: u32, wanted: impl Fn(&str) -> bool) {
    terminate_wide(process, |units| wanted(&String::from_utf16_lossy(units)));
}

/// The file name of the running image behind a handle, without its directory.
///
/// `None` when Windows will not say - a process that is already exiting, or one
/// this program may not ask about. Nothing is closed on an answer like that.
fn image_name_slice(handle: HANDLE, buffer: &mut [u16; LONGEST_PATH]) -> Option<&[u16]> {
    let mut written = buffer.len() as u32;

    // SAFETY: the buffer is described with its real length, and Windows writes
    // back how much of it was used.
    unsafe {
        QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(buffer.as_mut_ptr()),
            &mut written,
        )
        .ok()?;
    }

    Some(file_name_from_wide_path(&buffer[..written as usize]))
}

fn file_name_from_wide_path(path: &[u16]) -> &[u16] {
    let start = path
        .iter()
        .rposition(|&unit| unit == u16::from(b'\\') || unit == u16::from(b'/'))
        .map_or(0, |index| index + 1);
    &path[start..]
}

#[cfg(test)]
fn image_name(handle: HANDLE) -> Option<String> {
    let mut buffer = [0u16; LONGEST_PATH];
    image_name_slice(handle, &mut buffer).map(String::from_utf16_lossy)
}

/// The file name Windows reports for a process, without the padding that
/// follows it in the fixed-size field.
fn wide_name_of(entry: &PROCESSENTRY32W) -> &[u16] {
    let name = &entry.szExeFile;
    let padding = name.iter().position(|&unit| unit == 0);
    &name[..padding.unwrap_or(name.len())]
}

#[cfg(test)]
fn name_of(entry: &PROCESSENTRY32W) -> String {
    String::from_utf16_lossy(wide_name_of(entry))
}
#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str) -> PROCESSENTRY32W {
        let mut entry = PROCESSENTRY32W::default();
        for (slot, unit) in entry.szExeFile.iter_mut().zip(name.encode_utf16()) {
            *slot = unit;
        }

        entry
    }

    #[test]
    fn a_name_stops_where_the_padding_starts() {
        assert_eq!(name_of(&entry("lghub_agent.exe")), "lghub_agent.exe");
        assert_eq!(name_of(&entry("")), "");
    }

    #[test]
    fn wide_path_extracts_the_trailing_file_name_for_both_separators() {
        let backslash: Vec<u16> = r"C:\Program Files\LGHUB\lghub_agent.exe"
            .encode_utf16()
            .collect();
        let slash: Vec<u16> = "C:/LGHUB/lghub.exe".encode_utf16().collect();
        let bare: Vec<u16> = "lghub.exe".encode_utf16().collect();

        assert_eq!(
            String::from_utf16_lossy(file_name_from_wide_path(&backslash)),
            "lghub_agent.exe"
        );
        assert_eq!(
            String::from_utf16_lossy(file_name_from_wide_path(&slash)),
            "lghub.exe"
        );
        assert_eq!(
            String::from_utf16_lossy(file_name_from_wide_path(&bare)),
            "lghub.exe"
        );
        assert_eq!(file_name_from_wide_path(&[]), []);
    }
    #[test]
    fn a_name_no_process_has_matches_nothing() {
        assert_eq!(
            ids_of(|name| name == "no_such_process_of_ours.exe"),
            [] as [u32; 0]
        );
    }

    /// Every machine runs at least the process asking the question.
    #[test]
    fn the_listing_finds_the_program_that_is_asking() {
        assert_ne!(
            ids_of(|name| name.eq_ignore_ascii_case(&ours())),
            [] as [u32; 0]
        );
    }

    /// Listing repeatedly must not run the process out of handles.
    #[test]
    fn listing_over_and_over_leaves_nothing_open() {
        for _ in 0..64 {
            assert_ne!(
                ids_of(|name| name.eq_ignore_ascii_case(&ours())),
                [] as [u32; 0]
            );
        }
    }

    /// The process this test runs in is the one case where the outcome of a
    /// refused termination can be observed: reaching the next line is it.
    #[test]
    fn a_process_whose_name_is_not_wanted_is_left_running() {
        terminate(std::process::id(), |name| {
            name == "no_such_process_of_ours.exe"
        });
    }

    /// Whatever the predicate says, an id nothing is running under closes
    /// nothing. Id 0 belongs to the idle process and cannot be opened.
    #[test]
    fn an_id_that_names_nothing_closes_nothing() {
        terminate(0, |_| true);
    }

    /// The check has to see the same name the listing did, or the callers would
    /// pass a predicate that never matches and close nothing at all.
    #[test]
    fn the_name_read_from_a_handle_is_the_one_the_listing_reports() {
        // SAFETY: a pseudo handle to this process; nothing is opened or closed.
        let ourselves = unsafe { windows::Win32::System::Threading::GetCurrentProcess() };

        assert_eq!(
            image_name(ourselves).map(|name| name.to_lowercase()),
            Some(ours().to_lowercase())
        );
    }

    /// The file name of the running test binary.
    fn ours() -> String {
        std::env::current_exe()
            .ok()
            .and_then(|path| {
                path.file_name()
                    .map(|name| name.to_string_lossy().to_string())
            })
            .unwrap_or_default()
    }
}
