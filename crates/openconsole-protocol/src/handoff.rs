//! A per-launch key transfer. Never pass secret bytes in arguments or the environment.
use crate::{
    Secret,
    pipe::{Session, check},
};
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::windows::io::{FromRawHandle, OwnedHandle};
use std::ptr::{null, null_mut};
use windows_sys::Win32::Foundation::{
    GetHandleInformation, HANDLE, HANDLE_FLAG_INHERIT, SetHandleInformation,
};
use windows_sys::Win32::Storage::FileSystem::{FILE_TYPE_PIPE, GetFileType};
use windows_sys::Win32::System::Pipes::{CreatePipe, PeekNamedPipe};

/// Return a private read end for the launcher's restricted handle list.
pub fn prepare(session: Session<'_>) -> io::Result<Option<OwnedHandle>> {
    session.key.map(key_pipe).transpose()
}

fn key_pipe(key: &Secret) -> io::Result<OwnedHandle> {
    let mut read = null_mut();
    let mut write = null_mut();
    // Null security attributes make both ends non-inheritable. Queue the
    // entire key and close the writer before starting the reader process.
    let (read, mut write) = unsafe {
        check(CreatePipe(&mut read, &mut write, null(), key.len() as u32))?;
        (
            OwnedHandle::from_raw_handle(read),
            File::from_raw_handle(write),
        )
    };
    write.write_all(&key[..])?;
    Ok(read)
}

/// Consume the launcher's one-shot pipe before starting any console client.
///
/// # Safety
/// The caller must exclusively own the supplied inherited pipe handle and
/// must not use it after this call. No other reads may be pending.
pub unsafe fn receive(handle: usize) -> io::Result<Secret> {
    // Reject null, pseudo handles, and tagged aliases before adopting a
    // command-line value. A protected handle cannot safely be dropped.
    if handle == 0 || handle > u32::MAX as usize || handle & 3 != 0 {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let handle = handle as HANDLE;
    let mut flags = 0;
    unsafe { check(GetHandleInformation(handle, &mut flags))? };
    if flags != HANDLE_FLAG_INHERIT || unsafe { GetFileType(handle) } != FILE_TYPE_PIPE {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut reader = unsafe { File::from_raw_handle(handle) };
    let mut available = 0;
    unsafe {
        check(SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0))?;
        check(PeekNamedPipe(
            handle,
            null_mut(),
            0,
            null_mut(),
            &mut available,
            null_mut(),
        ))?;
    }
    let mut key = Secret::default();
    if available as usize != key.len() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    reader.read_exact(&mut key[..])?;
    Ok(key)
}
