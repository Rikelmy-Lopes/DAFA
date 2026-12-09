//! Platform adapter that opens a published file with its associated program.

use std::path::Path;

use crate::application::ports::{FileOpener, OpenError};

/// Opens files through the platform's default association.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemFileOpener;

impl FileOpener for SystemFileOpener {
    fn open(&self, path: &Path) -> Result<(), OpenError> {
        if !path.is_file() {
            return Err(OpenError::Unavailable(path.display().to_string()));
        }
        launch(path)
    }
}

#[cfg(target_os = "windows")]
fn launch(path: &Path) -> Result<(), OpenError> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    let operation: Vec<u16> = "open\0".encode_utf16().collect();
    let file: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: both strings are null-terminated and outlive the call.
    let result = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            operation.as_ptr(),
            file.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    if result as isize <= 32 {
        return Err(OpenError::Launch(format!(
            "ShellExecuteW returned {}",
            result as isize
        )));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn launch(path: &Path) -> Result<(), OpenError> {
    std::process::Command::new("xdg-open")
        .arg(path)
        .spawn()
        .map(|_| ())
        .map_err(|error| OpenError::Launch(error.to_string()))
}

#[cfg(not(any(target_os = "windows", target_os = "linux")))]
fn launch(_path: &Path) -> Result<(), OpenError> {
    Err(OpenError::Unsupported)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_a_path_that_is_not_a_file() {
        let opener = SystemFileOpener;

        let result = opener.open(Path::new("definitely-missing-file.bin"));

        assert!(matches!(result, Err(OpenError::Unavailable(_))));
    }
}
