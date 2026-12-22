use openconsole_rs_protocol::{handoff, pipe::Session};
use std::ffi::{OsStr, OsString};
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::Path;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{HANDLE, HANDLE_FLAG_INHERIT, SetHandleInformation};
use windows_sys::Win32::System::Threading::{
    CreateProcessW, DETACHED_PROCESS, DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT,
    InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST,
    PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROCESS_INFORMATION, STARTUPINFOEXW, STARTUPINFOW,
    UpdateProcThreadAttribute,
};

// Quote an argv element for CommandLineToArgvW, including empty arguments
// and literal backslashes immediately before quotes or the closing quote.
fn append_arg(command: &mut Vec<u16>, arg: &OsStr) {
    command.extend([32, 34]);
    let mut slashes = 0;
    for ch in arg.encode_wide() {
        if ch == 34 {
            command.extend(std::iter::repeat_n(92, slashes + 1));
        }
        command.push(ch);
        slashes = if ch == 92 { slashes + 1 } else { 0 };
    }
    command.extend(std::iter::repeat_n(92, slashes));
    command.push(34);
}

fn check(success: i32) -> io::Result<()> {
    if success == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

// The opaque list needs pointer-aligned storage and explicit destruction
// even if UpdateProcThreadAttribute or CreateProcessW fails.
struct Attributes(Vec<usize>);

impl Attributes {
    fn new() -> io::Result<Self> {
        let mut bytes = 0;
        unsafe {
            // The sizing call fails by design, returning the required size.
            InitializeProcThreadAttributeList(null_mut(), 1, 0, &mut bytes);
            if bytes == 0 {
                return Err(io::Error::last_os_error());
            }
            let mut storage = Vec::<usize>::with_capacity(bytes.div_ceil(size_of::<usize>()));
            check(InitializeProcThreadAttributeList(
                storage.as_mut_ptr().cast(),
                1,
                0,
                &mut bytes,
            ))?;
            Ok(Self(storage))
        }
    }

    fn as_ptr(&mut self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        self.0.as_mut_ptr().cast()
    }
}

impl Drop for Attributes {
    fn drop(&mut self) {
        unsafe { DeleteProcThreadAttributeList(self.as_ptr()) };
    }
}

pub fn spawn(
    image: &Path,
    session: Session<'_>,
    cols: u16,
    rows: u16,
    history: usize,
    args: &[OsString],
) -> io::Result<(OwnedHandle, u32)> {
    let image: Vec<_> = image.as_os_str().encode_wide().chain([0]).collect();
    let mut command: Vec<_> = format!(
        "OpenConsole.exe --persistent {} --namespace {}",
        session.name,
        session.scope.name()
    )
    .encode_utf16()
    .collect();
    let mut startup = STARTUPINFOEXW::default();
    let mut flags = DETACHED_PROCESS;
    // The attribute points to `handle`; both it and the pipe must outlive
    // the list. Never inherit the launcher's stdio or other handles.
    let reader = handoff::prepare(session)?;
    let handle;
    let mut attributes;
    if let Some(reader) = &reader {
        handle = reader.as_raw_handle();
        command.extend(format!(" --auth-handle {}", handle as usize).encode_utf16());
        attributes = Attributes::new()?;
        startup.lpAttributeList = attributes.as_ptr();
        startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
        flags |= EXTENDED_STARTUPINFO_PRESENT;
        unsafe {
            check(SetHandleInformation(
                handle,
                HANDLE_FLAG_INHERIT,
                HANDLE_FLAG_INHERIT,
            ))?;
            check(UpdateProcThreadAttribute(
                startup.lpAttributeList,
                0,
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                (&raw const handle).cast(),
                size_of::<HANDLE>(),
                null_mut(),
                null(),
            ))?;
        }
    } else {
        startup.StartupInfo.cb = size_of::<STARTUPINFOW>() as u32;
    }
    if history != 0 {
        command.extend(format!(" --history {history}").encode_utf16());
    }
    command.extend(format!(" --headless --width {cols} --height {rows} --").encode_utf16());
    for arg in args {
        append_arg(&mut command, arg);
    }
    command.push(0);
    let mut child = PROCESS_INFORMATION::default();
    // SAFETY: both strings are NUL terminated, command is mutable, and the
    // two new kernel handles are uniquely owned on success.
    unsafe {
        check(CreateProcessW(
            image.as_ptr(),
            command.as_mut_ptr(),
            null(),
            null(),
            reader.is_some().into(),
            flags,
            null(),
            null(),
            (&raw const startup).cast(),
            &mut child,
        ))?;
        drop(OwnedHandle::from_raw_handle(child.hThread));
        Ok((
            OwnedHandle::from_raw_handle(child.hProcess),
            child.dwProcessId,
        ))
    }
}
