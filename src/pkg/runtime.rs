//! State of a running service that `wsw status` cannot get from the SCM,
//! published by the service process in a named shared memory section.
//!
//! The section lives in memory only and goes away with the service process,
//! whatever the way it ends: nothing is written to the disk or the registry
//! and nothing stale is left behind. For now it holds the PID of the
//! external logger (`--logger`).

use std::io;
use std::sync::atomic::{AtomicU32, Ordering};

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, INVALID_HANDLE_VALUE, LocalFree,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows_sys::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_READ, FILE_MAP_WRITE, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile,
    OpenFileMappingW, PAGE_READWRITE, UnmapViewOfFile,
};

/// Identifies the layout of [`State`].
const MAGIC: u32 = 0x7773_7701; // "wsw", version 1

/// The system and the administrators own the section; authenticated users
/// can read it, like they can query the status of a service.
const SECURITY: &str = "D:(A;;GA;;;SY)(A;;GA;;;BA)(A;;GR;;;AU)";

#[repr(C)]
struct State {
    magic: AtomicU32,
    /// PID of the external logger, 0 while it is not running
    logger_pid: AtomicU32,
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Name of the section of a service. `Global\` because the service runs in
/// session 0 and `wsw status` in the session of the user. Object names are
/// compared without case, like service names, and may not hold a backslash.
fn section_name(service: &str) -> Vec<u16> {
    wide(&format!(
        r"Global\wsw-state-{}",
        service.to_lowercase().replace('\\', "_")
    ))
}

struct Handle(HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        // Safety: the handle is owned by this struct and closed only once.
        unsafe {
            CloseHandle(self.0);
        }
    }
}

struct View(MEMORY_MAPPED_VIEW_ADDRESS);

impl View {
    fn map(section: &Handle, access: u32) -> io::Result<Self> {
        // Safety: the handle is a valid section, at least as big as State.
        let view = unsafe { MapViewOfFile(section.0, access, 0, 0, size_of::<State>()) };
        if view.Value.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(View(view))
    }

    fn state(&self) -> &State {
        // Safety: the view is page aligned, holds a State made of atomics,
        // and stays mapped as long as `self`.
        unsafe { &*(self.0.Value as *const State) }
    }
}

impl Drop for View {
    fn drop(&mut self) {
        // Safety: the view was mapped by `map` and is unmapped only once.
        unsafe {
            UnmapViewOfFile(self.0);
        }
    }
}

/// The state published by a service process. Dropping it removes the
/// section (once `wsw status` has closed it too).
pub struct Published {
    view: View,
    _section: Handle,
}

// Safety: the view is only accessed through the atomics of `State`.
unsafe impl Send for Published {}
unsafe impl Sync for Published {}

impl Published {
    /// Creates the section of `service`.
    pub fn create(service: &str) -> io::Result<Self> {
        let sddl = wide(SECURITY);
        let mut descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        // Safety: `sddl` is NUL terminated, `descriptor` receives a pointer
        // to be freed with LocalFree.
        let converted = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                std::ptr::null_mut(),
            )
        };
        if converted == 0 {
            return Err(io::Error::last_os_error());
        }
        let attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor,
            bInheritHandle: 0,
        };
        let name = section_name(service);
        // Safety: the attributes and the name outlive the call. The section
        // is backed by the paging file.
        let (section, error) = unsafe {
            let section = CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                &attributes,
                PAGE_READWRITE,
                0,
                size_of::<State>() as u32,
                name.as_ptr(),
            );
            let error = GetLastError();
            LocalFree(descriptor);
            (section, error)
        };
        if section.is_null() {
            return Err(io::Error::from_raw_os_error(error as i32));
        }
        let section = Handle(section);
        if error == ERROR_ALREADY_EXISTS {
            // Not ours: it was not created with the security above
            return Err(io::Error::other("the section already exists"));
        }
        let view = View::map(&section, FILE_MAP_READ | FILE_MAP_WRITE)?;
        view.state().magic.store(MAGIC, Ordering::Release);
        Ok(Published {
            view,
            _section: section,
        })
    }

    /// Publishes the PID of the external logger, `None` when it is not
    /// running.
    pub fn set_logger_pid(&self, pid: Option<u32>) {
        self.view
            .state()
            .logger_pid
            .store(pid.unwrap_or(0), Ordering::Release);
    }
}

/// Reads the PID of the external logger published by the service process of
/// `service`: `Ok(None)` when the logger is not running. Fails if nothing is
/// published (the service does not run, or could not create the section) or
/// if it cannot be read.
pub fn logger_pid(service: &str) -> io::Result<Option<u32>> {
    let name = section_name(service);
    // Safety: the name is NUL terminated.
    let section = unsafe { OpenFileMappingW(FILE_MAP_READ, 0, name.as_ptr()) };
    if section.is_null() {
        return Err(io::Error::last_os_error());
    }
    let section = Handle(section);
    let view = View::map(&section, FILE_MAP_READ)?;
    let state = view.state();
    if state.magic.load(Ordering::Acquire) != MAGIC {
        return Err(io::Error::other("unknown layout"));
    }
    Ok(Some(state.logger_pid.load(Ordering::Acquire)).filter(|pid| *pid != 0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publishes_the_logger_pid() {
        // `Global\` needs a privilege that the tests may not have: the name
        // is only checked here, the section is exercised by the service
        let name = String::from_utf16_lossy(&section_name(r"My\Svc"));
        assert_eq!(name, "Global\\wsw-state-my_svc\0");
    }
}
