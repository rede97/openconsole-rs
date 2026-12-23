use crate::{Secret, auth};

use std::ffi::{CString, OsString};
use std::fs::File;
use std::io;
use std::os::windows::ffi::OsStringExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::time::Instant;

use windows_sys::Win32::Foundation::{
    ERROR_IO_INCOMPLETE, ERROR_IO_PENDING, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, HANDLE,
    INVALID_HANDLE_VALUE, WAIT_TIMEOUT,
};
use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidA;
use windows_sys::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACL, ACL_REVISION, AddAccessAllowedAce, EqualSid, GetTokenInformation,
    InitializeAcl, InitializeSecurityDescriptor, PSID, SECURITY_ATTRIBUTES, SECURITY_DESCRIPTOR,
    SECURITY_MAX_SID_SIZE, SetSecurityDescriptorDacl, TOKEN_GROUPS, TOKEN_INFORMATION_CLASS,
    TOKEN_MANDATORY_LABEL, TOKEN_QUERY, TOKEN_USER, TokenIntegrityLevel, TokenLogonSid, TokenUser,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileA, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, FILE_GENERIC_READ,
    FILE_WRITE_DATA, OPEN_EXISTING, PIPE_ACCESS_DUPLEX, ReadFile, SECURITY_IDENTIFICATION,
    SECURITY_SQOS_PRESENT, WriteFile,
};
use windows_sys::Win32::System::IO::{
    CancelIoEx, GetOverlappedResult, GetOverlappedResultEx, OVERLAPPED,
};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeA, DisconnectNamedPipe, GetNamedPipeClientProcessId,
    GetNamedPipeServerProcessId, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, WaitNamedPipeA,
};
use windows_sys::Win32::System::SystemServices::SECURITY_DESCRIPTOR_REVISION;
use windows_sys::Win32::System::Threading::{
    CreateEventW, GetCurrentProcess, INFINITE, OpenProcess, OpenProcessToken, PROCESS_NAME_NATIVE,
    PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};

// GENERIC_WRITE would also grant FILE_CREATE_PIPE_INSTANCE.
const CLIENT_ACCESS: u32 = FILE_GENERIC_READ | FILE_WRITE_DATA;

/// Whether a name is a valid local v1 namespace or session identifier.
pub fn valid_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

pub const DEFAULT_NAMESPACE: &str = "default";
pub const MAX_HISTORY_BYTES: usize = 64 * 1024 * 1024;
pub const HISTORY_CHUNK: usize = 32 * 1024;

/// Parse a byte budget with an optional B, KiB or MiB suffix (up to 64 MiB).
pub fn history_bytes(value: &str) -> io::Result<usize> {
    let (digits, unit) = value.split_at(value.bytes().take_while(u8::is_ascii_digit).count());
    let multiplier = match unit.to_ascii_lowercase().as_str() {
        "" | "b" => 1,
        "kib" => 1024,
        "mib" => 1024 * 1024,
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected bytes, KiB or MiB",
            ));
        }
    };
    digits
        .parse::<usize>()
        .ok()
        .and_then(|n| n.checked_mul(multiplier))
        .filter(|&n| n <= MAX_HISTORY_BYTES)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "history size must be 0..=64MiB",
            )
        })
}

/// The owner is a Windows identity, not a user-provided label or a PID.
/// The logon SID partitions simultaneous logons of the same account.
pub struct Namespace {
    owner: String,
    name: String,
    prefix: String,
}

impl Namespace {
    /// Resolve a namespace for the current Windows user and logon.
    pub fn current(name: &str) -> io::Result<Self> {
        if !valid_name(name) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid namespace",
            ));
        }
        let token = token(unsafe { GetCurrentProcess() })?;
        let sid = |class| -> io::Result<String> {
            let mut buffer = SidBuffer::default();
            let sid = buffer.query(&token, class)?;
            let mut text = null_mut();
            // SAFETY: sid points into buffer. Windows owns the NUL-terminated
            // decimal SID representation until we free it with LocalFree.
            unsafe {
                check(ConvertSidToStringSidA(sid, &mut text))?;
                let value = std::ffi::CStr::from_ptr(text.cast())
                    .to_string_lossy()
                    .into_owned();
                windows_sys::Win32::Foundation::LocalFree(text.cast());
                Ok(value)
            }
        };
        let owner = sid(TokenUser)?;
        let logon = sid(TokenLogonSid)?;
        let name = name.to_ascii_lowercase();
        let prefix = format!("reconsole.v1.{owner}.{logon}.{name}.");
        Ok(Self {
            owner,
            name,
            prefix,
        })
    }

    pub fn owner(&self) -> &str {
        &self.owner
    }
    pub fn name(&self) -> &str {
        &self.name
    }
    pub fn prefix(&self) -> &str {
        &self.prefix
    }

    /// Validate a name and bind it to an optional capability. No I/O yet.
    pub fn session<'a>(
        &'a self,
        name: &'a str,
        key: Option<&'a Secret>,
    ) -> io::Result<Session<'a>> {
        if !valid_name(name) || self.prefix.len() + name.len() + 14 > 256 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid session name",
            ));
        }
        Ok(Session {
            scope: self,
            name,
            key,
        })
    }
}

#[derive(Clone, Copy)]
pub struct Session<'a> {
    pub scope: &'a Namespace,
    pub name: &'a str,
    pub(crate) key: Option<&'a Secret>,
}

impl Session<'_> {
    pub fn auth_mode(&self) -> &'static str {
        if self.key.is_some() { "key" } else { "user" }
    }

    fn pipe_name(&self, channel: &str) -> io::Result<CString> {
        if !matches!(channel, "ctl" | "vt" | "hist" | "snap") {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        Ok(CString::new(format!(
            r"\\.\pipe\{}{}.{channel}",
            self.scope.prefix,
            self.name.to_ascii_lowercase()
        ))?)
    }
}

pub(crate) fn check(success: i32) -> io::Result<()> {
    if success == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

pub(crate) fn token(process: HANDLE) -> io::Result<OwnedHandle> {
    let mut handle = null_mut();
    unsafe {
        check(OpenProcessToken(process, TOKEN_QUERY, &mut handle))?;
        Ok(OwnedHandle::from_raw_handle(handle))
    }
}

// TokenLogonSid returns one TOKEN_GROUPS entry; the other two queries have
// smaller headers. The returned SID points into this aligned backing store.
#[repr(C)]
#[derive(Default)]
pub(crate) struct SidBuffer {
    groups: TOKEN_GROUPS,
    storage: [u32; SECURITY_MAX_SID_SIZE as usize / 4],
}

impl SidBuffer {
    pub(crate) fn query(
        &mut self,
        token: &OwnedHandle,
        class: TOKEN_INFORMATION_CLASS,
    ) -> io::Result<PSID> {
        let buffer = std::ptr::from_mut(self);
        let mut size = 0;
        unsafe {
            check(GetTokenInformation(
                token.as_raw_handle(),
                class,
                buffer.cast(),
                size_of::<Self>() as u32,
                &mut size,
            ))?;
            if class == TokenUser {
                Ok((*buffer.cast::<TOKEN_USER>()).User.Sid)
            } else if class == TokenIntegrityLevel {
                Ok((*buffer.cast::<TOKEN_MANDATORY_LABEL>()).Label.Sid)
            } else if class == TokenLogonSid && self.groups.GroupCount == 1 {
                Ok(self.groups.Groups[0].Sid)
            } else {
                Err(io::ErrorKind::PermissionDenied.into())
            }
        }
    }
}

fn verify_peer(pid: u32) -> io::Result<OwnedHandle> {
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        return Err(io::Error::last_os_error());
    }
    let peer = unsafe { OwnedHandle::from_raw_handle(handle) };
    let ours = token(unsafe { GetCurrentProcess() })?;
    let theirs = token(peer.as_raw_handle())?;
    let mut a = SidBuffer::default();
    let mut b = SidBuffer::default();
    for class in [TokenUser, TokenLogonSid, TokenIntegrityLevel] {
        if unsafe { EqualSid(a.query(&ours, class)?, b.query(&theirs, class)?) } == 0 {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
    }
    Ok(peer)
}

fn image(process: HANDLE) -> io::Result<PathBuf> {
    let mut path = [0u16; 32768];
    let mut len = path.len() as u32;
    unsafe {
        check(QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_NATIVE,
            path.as_mut_ptr(),
            &mut len,
        ))?;
    }
    Ok(OsString::from_wide(&path[..len as usize]).into())
}

fn adjacent_host(mut client: PathBuf, server: &Path) -> bool {
    // Compare full native image names, not normalized Path components.
    ["OpenConsole.exe", "openconsole-cpui.exe"]
        .into_iter()
        .any(|name| {
            client.set_file_name(name);
            server.as_os_str().eq_ignore_ascii_case(client.as_os_str())
        })
}

/// Read the server PID from the kernel for a connected local pipe.
pub fn server_pid(file: &File) -> io::Result<u32> {
    let mut pid = 0;
    check(unsafe { GetNamedPipeServerProcessId(file.as_raw_handle(), &mut pid) })?;
    Ok(pid)
}

/// Open and authenticate `ctl`, `vt`, `snap` or `hist`. Use [`read`] and
/// [`write_all`] on this handle, not synchronous file I/O.
pub fn open_overlapped(
    session: Session<'_>,
    channel: &str,
    expected_pid: Option<u32>,
) -> io::Result<File> {
    let name = session.pipe_name(channel)?;
    let open = || unsafe {
        CreateFileA(
            name.as_ptr().cast(),
            CLIENT_ACCESS,
            0,
            null(),
            OPEN_EXISTING,
            FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
            null_mut(),
        )
    };
    let mut handle = open();
    if handle == INVALID_HANDLE_VALUE {
        let err = io::Error::last_os_error();
        if channel != "ctl" || err.raw_os_error() != Some(ERROR_PIPE_BUSY as i32) {
            return Err(err);
        }
        check(unsafe { WaitNamedPipeA(name.as_ptr().cast(), 250) })?;
        handle = open();
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
    }
    let file = unsafe { File::from_raw_handle(handle) };
    let pid = server_pid(&file)?;
    if expected_pid.is_some_and(|expected| expected != pid) {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "session name belongs to another host",
        ));
    }
    let server = verify_peer(pid)?;
    let client_image = image(unsafe { GetCurrentProcess() })?;
    if !adjacent_host(client_image, &image(server.as_raw_handle())?) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "pipe server is not an adjacent OpenConsole.exe or openconsole-cpui.exe",
        ));
    }
    if let Some(key) = session.key {
        auth::client(&file, key, name.as_bytes(), pid)?;
    }
    Ok(file)
}

// Each operation has its own event so concurrent reads and writes cannot
// satisfy one another's waits. Never release the stack or buffer while pending.
fn overlapped(
    file: &File,
    timeout_ms: u32,
    cancelled: impl FnOnce() -> bool,
    start: impl FnOnce(HANDLE, *mut OVERLAPPED) -> i32,
) -> io::Result<usize> {
    let handle = file.as_raw_handle();
    let event = unsafe { CreateEventW(null(), 1, 0, null()) };
    if event.is_null() {
        return Err(io::Error::last_os_error());
    }
    let event = unsafe { OwnedHandle::from_raw_handle(event) };
    let mut operation = OVERLAPPED {
        hEvent: event.as_raw_handle(),
        ..Default::default()
    };
    let ov = &raw mut operation;
    if start(handle, ov) == 0 {
        let err = io::Error::last_os_error();
        if err.raw_os_error() != Some(ERROR_IO_PENDING as i32) {
            return Err(err);
        }
        // A cancellation before submission cannot be seen by CancelIoEx.
        // Check once after submission, and always reap the OVERLAPPED below.
        if cancelled() {
            unsafe { CancelIoEx(handle, ov) };
        }
    }
    let mut bytes = 0;
    unsafe {
        if GetOverlappedResultEx(handle, ov, &mut bytes, timeout_ms, 0) == 0 {
            let err = io::Error::last_os_error();
            if !matches!(
                err.raw_os_error().map(|v| v as u32),
                Some(WAIT_TIMEOUT | ERROR_IO_INCOMPLETE)
            ) {
                return Err(err);
            }
            CancelIoEx(handle, ov);
            // Completion may have won the race with cancellation.
            if GetOverlappedResult(handle, ov, &mut bytes, 1) == 0 {
                return Err(io::ErrorKind::TimedOut.into());
            }
        }
    }
    Ok(bytes as usize)
}

/// Read from an overlapped pipe. A timeout cancels and drains only this read.
pub fn read(file: &File, buf: &mut [u8], timeout_ms: u32) -> io::Result<usize> {
    let len = buf.len().min(u32::MAX as usize) as u32;
    overlapped(
        file,
        timeout_ms,
        || false,
        |handle, ov| unsafe { ReadFile(handle, buf.as_mut_ptr(), len, null_mut(), ov) },
    )
}

/// Write the complete buffer within the supplied timeout.
pub fn write_all(file: &File, mut buf: &[u8], timeout_ms: u32) -> io::Result<()> {
    let start = (timeout_ms != INFINITE).then(Instant::now);
    let mut remaining = timeout_ms;
    while !buf.is_empty() {
        let len = buf.len().min(u32::MAX as usize) as u32;
        let n = overlapped(
            file,
            remaining,
            || false,
            |handle, ov| unsafe { WriteFile(handle, buf.as_ptr(), len, null_mut(), ov) },
        )?;
        if n == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        buf = &buf[n..];
        if !buf.is_empty()
            && let Some(start) = start
        {
            remaining = timeout_ms.saturating_sub(start.elapsed().as_millis() as u32);
        }
    }
    Ok(())
}

/// Host-side local pipe restricted to one authenticated peer at a time.
pub struct Listener {
    file: File,
    name: CString,
}

impl Listener {
    pub fn new(session: Session<'_>, channel: &str) -> io::Result<Self> {
        let name = session.pipe_name(channel)?;
        let ours = token(unsafe { GetCurrentProcess() })?;
        let mut sid = SidBuffer::default();
        let logon = sid.query(&ours, TokenLogonSid)?;
        const ACL_SIZE: usize =
            size_of::<ACL>() + size_of::<ACCESS_ALLOWED_ACE>() + SECURITY_MAX_SID_SIZE as usize;
        let mut storage = [0u32; ACL_SIZE / 4];
        let acl = storage.as_mut_ptr().cast();
        let mut descriptor = SECURITY_DESCRIPTOR::default();
        let sd = (&raw mut descriptor).cast();
        let attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd,
            bInheritHandle: 0,
        };
        let capacity = if channel == "ctl" { 4096 } else { 65536 };
        // ACL, absolute security descriptor and SID stay live through creation.
        unsafe {
            check(InitializeAcl(acl, ACL_SIZE as u32, ACL_REVISION))?;
            check(AddAccessAllowedAce(acl, ACL_REVISION, CLIENT_ACCESS, logon))?;
            check(InitializeSecurityDescriptor(
                sd,
                SECURITY_DESCRIPTOR_REVISION,
            ))?;
            check(SetSecurityDescriptorDacl(sd, 1, acl, 0))?;
            let handle = CreateNamedPipeA(
                name.as_ptr().cast(),
                PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE | FILE_FLAG_OVERLAPPED,
                PIPE_TYPE_BYTE | PIPE_REJECT_REMOTE_CLIENTS,
                1,
                capacity,
                capacity,
                0,
                &attributes,
            );
            if handle == INVALID_HANDLE_VALUE {
                return Err(io::Error::last_os_error());
            }
            Ok(Self {
                file: File::from_raw_handle(handle),
                name,
            })
        }
    }

    pub fn connect(
        &self,
        session: Session<'_>,
        expected_pid: Option<u32>,
        timeout_ms: u32,
    ) -> io::Result<u32> {
        self.connect_unless(session, expected_pid, timeout_ms, || false)
    }

    /// Pair cancellation with disconnect() to wake a pending connection.
    pub fn connect_unless(
        &self,
        session: Session<'_>,
        expected_pid: Option<u32>,
        timeout_ms: u32,
        cancelled: impl FnOnce() -> bool,
    ) -> io::Result<u32> {
        let connection = overlapped(&self.file, timeout_ms, cancelled, |handle, ov| unsafe {
            ConnectNamedPipe(handle, ov)
        });
        let peer = (|| {
            if let Err(err) = connection
                && err.raw_os_error() != Some(ERROR_PIPE_CONNECTED as i32)
            {
                return Err(err);
            }
            let mut pid = 0;
            check(unsafe { GetNamedPipeClientProcessId(self.file.as_raw_handle(), &mut pid) })?;
            if expected_pid.is_some_and(|expected| expected != pid) {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            let _peer = verify_peer(pid)?;
            if let Some(key) = session.key {
                auth::server(&self.file, key, self.name.as_bytes(), pid)?;
            }
            Ok(pid)
        })();
        if peer.is_err() {
            self.disconnect();
        }
        peer
    }

    pub fn read(&self, buf: &mut [u8], timeout_ms: u32) -> io::Result<usize> {
        read(&self.file, buf, timeout_ms)
    }

    pub fn write_all(&self, buf: &[u8], timeout_ms: u32) -> io::Result<()> {
        write_all(&self.file, buf, timeout_ms)
    }

    pub fn disconnect(&self) {
        unsafe {
            CancelIoEx(self.file.as_raw_handle(), null());
            DisconnectNamedPipe(self.file.as_raw_handle());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_exact_adjacent_host_images_are_trusted() {
        let trusted = |server: &str| {
            adjacent_host(
                PathBuf::from(r"\Device\HarddiskVolume3\bin\conview.exe"),
                Path::new(server),
            )
        };
        assert!(trusted(r"\Device\HarddiskVolume3\bin\OpenConsole.exe"));
        assert!(trusted(r"\Device\HarddiskVolume3\BIN\OpenConsole-CPUI.EXE"));
        for other in [
            r"\Device\HarddiskVolume4\bin\openconsole-cpui.exe",
            r"\Device\HarddiskVolume3\bin2\OpenConsole.exe",
            r"\Device\HarddiskVolume3\bin\sub\openconsole-cpui.exe",
            r"\Device\HarddiskVolume3\bin\.\OpenConsole.exe",
            r"\Device\HarddiskVolume3\bin\fake-openconsole-cpui.exe",
            r"\Device\HarddiskVolume3\bin\openconsole-cpui.exe.bak",
            r"\Device\HarddiskVolume3\bin\openconsole-cpui.exe:stream",
            r"openconsole-cpui.exe",
        ] {
            assert!(!trusted(other), "{other}");
        }
    }
}
