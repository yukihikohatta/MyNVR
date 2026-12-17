//! Thin wrappers of the Windows API calls MyNVR needs.

use std::ffi::c_void;
use std::io;
use std::os::windows::io::{AsRawHandle, RawHandle};
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, HLOCAL, LocalFree, WAIT_OBJECT_0,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::{
    GetTokenInformation, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER,
    TokenUser,
};
use windows_sys::Win32::System::Console::{
    AllocConsole, CTRL_BREAK_EVENT, GenerateConsoleCtrlEvent, GetConsoleCP, GetConsoleProcessList,
    GetConsoleWindow,
};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject, TerminateJobObject,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, CreateMutexW, GetCurrentProcess, OpenEventW, OpenMutexW, OpenProcessToken,
    ResetEvent, SetEvent, WaitForSingleObject,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    MB_ICONERROR, MB_SETFOREGROUND, MessageBoxW, SW_HIDE, ShowWindow,
};

pub const SYNCHRONIZE: u32 = 0x0010_0000;
pub const EVENT_MODIFY_STATE: u32 = 0x0002;
pub const ERROR_ACCESS_DENIED: u32 = 5;

/// A string as Windows takes it: UTF-16 ending in a zero.
pub fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// A handle that is closed when dropped.
pub struct Handle(pub HANDLE);

// kernel object handles may be used from any thread
unsafe impl Send for Handle {}
unsafe impl Sync for Handle {}

impl Drop for Handle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CloseHandle(self.0) };
        }
    }
}

impl Handle {
    fn checked(handle: HANDLE) -> io::Result<Self> {
        if handle.is_null() {
            Err(io::Error::last_os_error())
        } else {
            Ok(Self(handle))
        }
    }
}

/// A job object that kills its processes when its last handle closes.
pub fn create_kill_on_close_job() -> io::Result<Handle> {
    let job = Handle::checked(unsafe { CreateJobObjectW(null(), null()) })?;
    let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
    info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    let ok = unsafe {
        SetInformationJobObject(
            job.0,
            JobObjectExtendedLimitInformation,
            &info as *const _ as *const c_void,
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    };

    if ok == 0 {
        return Err(io::Error::last_os_error());
    }

    Ok(job)
}

pub fn assign_to_job(job: &Handle, process: RawHandle) -> io::Result<()> {
    if unsafe { AssignProcessToJobObject(job.0, process as HANDLE) } == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

pub fn terminate_job(job: &Handle) {
    unsafe { TerminateJobObject(job.0, 1) };
}

/// Terminate the descendants of this process when it exits.
///
/// Windows does not stop child processes when their parent dies, so an ffmpeg
/// started by a process that was terminated would keep running. The process
/// joins a job object whose only handle it holds for the rest of its life,
/// and the job kills every process left in it once that handle is closed.
pub fn kill_children_on_exit() {
    if let Ok(job) = create_kill_on_close_job()
        && unsafe { AssignProcessToJobObject(job.0, GetCurrentProcess()) } != 0
    {
        std::mem::forget(job);
    }
}

#[link(name = "ntdll")]
unsafe extern "system" {
    fn NtResumeProcess(process: HANDLE) -> i32;
}

/// Resume a process created suspended.
pub fn resume_process(child: &std::process::Child) {
    unsafe { NtResumeProcess(child.as_raw_handle() as HANDLE) };
}

/// Send Ctrl+Break to a process group that shares this console.
pub fn send_ctrl_break(pid: u32) -> bool {
    unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, pid) != 0 }
}

/// Make sure there is a console the services share, hidden if created.
///
/// Console programs started without one each open a console window, and the
/// launcher stops go2rtc with a console control event, which needs a shared
/// console.
pub fn ensure_console() {
    unsafe {
        // fails without a console, unlike GetConsoleWindow also for one that
        // has no window
        if GetConsoleCP() != 0 {
            return;
        }

        if AllocConsole() != 0 {
            let window = GetConsoleWindow();

            if !window.is_null() {
                ShowWindow(window, SW_HIDE);
            }
        }
    }
}

/// Whether the console was opened for this process, by a double click: only
/// this process is attached to it.
pub fn console_opened_for_this() -> bool {
    let mut processes = [0u32; 4];
    let count = unsafe { GetConsoleProcessList(processes.as_mut_ptr(), processes.len() as u32) };
    count == 1
}

/// Show an error in a message box, over the window hwnd if it is not 0.
pub fn show_error(text: &str, hwnd: usize) {
    let text = wide(text);
    let title = wide("MyNVR");
    unsafe {
        MessageBoxW(
            hwnd as *mut c_void,
            text.as_ptr(),
            title.as_ptr(),
            MB_ICONERROR | MB_SETFOREGROUND,
        )
    };
}

/// The SDDL string of the SID of the user running this process.
fn user_sid() -> io::Result<String> {
    unsafe {
        let mut token: HANDLE = null_mut();

        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return Err(io::Error::last_os_error());
        }

        let token = Handle(token);
        let mut buffer = vec![0u64; 64];
        let mut length = 0u32;

        if GetTokenInformation(
            token.0,
            TokenUser,
            buffer.as_mut_ptr() as *mut c_void,
            (buffer.len() * 8) as u32,
            &mut length,
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }

        let user = &*(buffer.as_ptr() as *const TOKEN_USER);
        let mut text: *mut u16 = null_mut();

        if ConvertSidToStringSidW(user.User.Sid, &mut text) == 0 {
            return Err(io::Error::last_os_error());
        }

        let mut len = 0;
        while *text.add(len) != 0 {
            len += 1;
        }

        let sid = String::from_utf16_lossy(std::slice::from_raw_parts(text, len));
        LocalFree(text as HLOCAL);
        Ok(sid)
    }
}

/// Security attributes with full access for SYSTEM, administrators and the
/// user running this process, for objects in the Global namespace.
pub struct SecurityAttributes {
    pub attributes: SECURITY_ATTRIBUTES,
    descriptor: PSECURITY_DESCRIPTOR,
}

impl Drop for SecurityAttributes {
    fn drop(&mut self) {
        if !self.descriptor.is_null() {
            unsafe { LocalFree(self.descriptor as HLOCAL) };
        }
    }
}

pub fn security_attributes() -> io::Result<SecurityAttributes> {
    let sddl = wide(&format!(
        "D:(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;{})",
        user_sid()?
    ));
    let mut descriptor: PSECURITY_DESCRIPTOR = null_mut();

    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            SDDL_REVISION_1,
            &mut descriptor,
            null_mut(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }

    Ok(SecurityAttributes {
        attributes: SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor,
            bInheritHandle: 0,
        },
        descriptor,
    })
}

/// Create a named mutex. Returns None when it exists already.
pub fn create_mutex(
    attributes: Option<&SecurityAttributes>,
    name: &str,
) -> io::Result<Option<Handle>> {
    let name = wide(name);
    let attributes = attributes.map_or(null(), |a| &a.attributes as *const _);
    let handle = Handle::checked(unsafe { CreateMutexW(attributes, 0, name.as_ptr()) })?;

    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        return Ok(None);
    }

    Ok(Some(handle))
}

pub fn open_mutex(name: &str) -> io::Result<Handle> {
    let name = wide(name);
    Handle::checked(unsafe { OpenMutexW(SYNCHRONIZE, 0, name.as_ptr()) })
}

/// Create a named manual reset event.
pub fn create_event(attributes: Option<&SecurityAttributes>, name: &str) -> io::Result<Handle> {
    let name = wide(name);
    let attributes = attributes.map_or(null(), |a| &a.attributes as *const _);
    Handle::checked(unsafe { CreateEventW(attributes, 1, 0, name.as_ptr()) })
}

pub fn open_event(name: &str) -> io::Result<Handle> {
    let name = wide(name);
    Handle::checked(unsafe { OpenEventW(EVENT_MODIFY_STATE, 0, name.as_ptr()) })
}

pub fn set_event(event: &Handle) {
    unsafe { SetEvent(event.0) };
}

pub fn reset_event(event: &Handle) {
    unsafe { ResetEvent(event.0) };
}

/// Wait for an object to be signaled, true if it was within the timeout.
pub fn wait(handle: &Handle, millis: u32) -> bool {
    unsafe { WaitForSingleObject(handle.0, millis) == WAIT_OBJECT_0 }
}
