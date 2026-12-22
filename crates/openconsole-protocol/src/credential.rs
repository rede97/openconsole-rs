//! Current-user DPAPI credentials. Use a trusted local parent directory: the
//! final component is opened without following links, not the directory chain.

use std::fs::{File, Metadata};
use std::io::{self, Read, Write};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::MetadataExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::path::{Path, absolute};
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{INVALID_HANDLE_VALUE, LocalFree};
use windows_sys::Win32::Security::Cryptography::{
    CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
};
use windows_sys::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACL, ACL_REVISION, AddAccessAllowedAce, InitializeAcl,
    InitializeSecurityDescriptor, SE_DACL_PROTECTED, SECURITY_ATTRIBUTES, SECURITY_DESCRIPTOR,
    SECURITY_MAX_SID_SIZE, SetSecurityDescriptorControl, SetSecurityDescriptorDacl,
    SetSecurityDescriptorOwner, TokenUser,
};
use windows_sys::Win32::Storage::FileSystem::{
    CREATE_NEW, CreateFileW, DELETE, FILE_ALL_ACCESS, FILE_ATTRIBUTE_DEVICE,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_DISPOSITION_INFO, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_NAME_OPENED, FILE_READ_ATTRIBUTES, FILE_SHARE_READ,
    FILE_TYPE_DISK, FileDispositionInfo, GetDriveTypeW, GetFileType, GetFinalPathNameByHandleW,
    GetVolumeInformationByHandleW, OPEN_EXISTING, SECURITY_ANONYMOUS, SECURITY_SQOS_PRESENT,
    SetFileInformationByHandle, VOLUME_NAME_GUID,
};
use windows_sys::Win32::System::SystemServices::{
    FILE_PERSISTENT_ACLS, SECURITY_DESCRIPTOR_REVISION,
};
use windows_sys::Win32::System::Threading::GetCurrentProcess;
use windows_sys::Win32::System::WindowsProgramming::{DRIVE_FIXED, DRIVE_RAMDISK, DRIVE_REMOVABLE};
use zeroize::Zeroize;

use crate::{
    Secret,
    pipe::{SidBuffer, check, token},
};

const MAX_BLOB: usize = 16 * 1024;

fn input(bytes: &[u8]) -> io::Result<CRYPT_INTEGER_BLOB> {
    Ok(CRYPT_INTEGER_BLOB {
        cbData: bytes
            .len()
            .try_into()
            .map_err(|_| io::ErrorKind::InvalidInput)?,
        pbData: bytes.as_ptr().cast_mut(),
    })
}

#[derive(Default)]
struct Output(CRYPT_INTEGER_BLOB);

impl Output {
    fn bytes(&mut self) -> &mut [u8] {
        if self.0.cbData == 0 {
            return &mut [];
        }
        // Successful DPAPI calls return an owned LocalAlloc buffer.
        unsafe { std::slice::from_raw_parts_mut(self.0.pbData, self.0.cbData as usize) }
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        if !self.0.pbData.is_null() {
            self.bytes().zeroize();
            unsafe { LocalFree(self.0.pbData.cast()) };
        }
    }
}

fn open(path: &Path, security: Option<&SECURITY_ATTRIBUTES>) -> io::Result<File> {
    let path = absolute(path)?;
    let [drive, b':', b'\\', rest @ ..] = path.as_os_str().as_encoded_bytes() else {
        return Err(io::ErrorKind::InvalidInput.into());
    };
    // Ordinary drive paths only: no UNC, device namespaces or alternate streams.
    let root = [*drive as u16, b':' as u16, b'\\' as u16, 0];
    if !drive.is_ascii_alphabetic()
        || rest.iter().any(|&b| matches!(b, b':' | 0))
        || !matches!(
            unsafe { GetDriveTypeW(root.as_ptr()) },
            DRIVE_FIXED | DRIVE_REMOVABLE | DRIVE_RAMDISK
        )
    {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let name: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
    let (access, share, disposition) = if security.is_some() {
        (
            FILE_GENERIC_WRITE | FILE_READ_ATTRIBUTES | DELETE,
            0,
            CREATE_NEW,
        )
    } else {
        (FILE_GENERIC_READ, FILE_SHARE_READ, OPEN_EXISTING)
    };
    let handle = unsafe {
        CreateFileW(
            name.as_ptr(),
            access,
            share,
            security.map_or(null(), std::ptr::from_ref),
            disposition,
            FILE_FLAG_OPEN_REPARSE_POINT | SECURITY_SQOS_PRESENT | SECURITY_ANONYMOUS,
            null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { File::from_raw_handle(handle) })
}

fn regular_file(file: &File) -> io::Result<Metadata> {
    let handle = file.as_raw_handle();
    // Network shares have no volume GUID. Query the required size only.
    if unsafe { GetFileType(handle) } != FILE_TYPE_DISK
        || unsafe {
            GetFinalPathNameByHandleW(handle, null_mut(), 0, VOLUME_NAME_GUID | FILE_NAME_OPENED)
        } == 0
    {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let meta = file.metadata()?;
    if !meta.is_file()
        || meta.file_attributes() & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DEVICE) != 0
    {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(meta)
}

fn create(path: &Path) -> io::Result<File> {
    let ours = token(unsafe { GetCurrentProcess() })?;
    let mut sid = SidBuffer::default();
    let user = sid.query(&ours, TokenUser)?;
    const ACL_SIZE: usize =
        size_of::<ACL>() + size_of::<ACCESS_ALLOWED_ACE>() + SECURITY_MAX_SID_SIZE as usize;
    let mut storage = [0u32; ACL_SIZE / 4];
    let acl = storage.as_mut_ptr().cast();
    let mut descriptor = SECURITY_DESCRIPTOR::default();
    let sd = (&raw mut descriptor).cast();
    unsafe {
        check(InitializeAcl(acl, ACL_SIZE as u32, ACL_REVISION))?;
        check(AddAccessAllowedAce(
            acl,
            ACL_REVISION,
            FILE_ALL_ACCESS,
            user,
        ))?;
        check(InitializeSecurityDescriptor(
            sd,
            SECURITY_DESCRIPTOR_REVISION,
        ))?;
        check(SetSecurityDescriptorOwner(sd, user, 0))?;
        check(SetSecurityDescriptorDacl(sd, 1, acl, 0))?;
        check(SetSecurityDescriptorControl(
            sd,
            SE_DACL_PROTECTED,
            SE_DACL_PROTECTED,
        ))?;
    }
    let security = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd,
        bInheritHandle: 0,
    };
    open(path, Some(&security))
}

fn write(file: &mut File, data: &[u8]) -> io::Result<()> {
    regular_file(file)?;
    let mut flags = 0;
    unsafe {
        check(GetVolumeInformationByHandleW(
            file.as_raw_handle(),
            null_mut(),
            0,
            null_mut(),
            null_mut(),
            &mut flags,
            null_mut(),
            0,
        ))?;
    }
    if flags & FILE_PERSISTENT_ACLS == 0 {
        return Err(io::ErrorKind::Unsupported.into());
    }
    file.write_all(data)?;
    file.sync_all()
}

// ConDrv can call ExitProcess during launch, bypassing Rust destructors.
// Let Windows roll back the exclusive file by handle until startup succeeds.
pub struct PendingFile(File);

impl PendingFile {
    fn delete_on_close(&self, delete: bool) -> io::Result<()> {
        let disposition = FILE_DISPOSITION_INFO { DeleteFile: delete };
        unsafe {
            check(SetFileInformationByHandle(
                self.0.as_raw_handle(),
                FileDispositionInfo,
                (&raw const disposition).cast(),
                size_of::<FILE_DISPOSITION_INFO>() as u32,
            ))
        }
    }

    pub fn persist(self) -> io::Result<()> {
        self.delete_on_close(false)
    }
}

pub fn save(path: &Path, key: &Secret, context: &[u8]) -> io::Result<PendingFile> {
    let mut output = Output::default();
    unsafe {
        check(CryptProtectData(
            &input(&key[..])?,
            null(),
            &input(context)?,
            null(),
            null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output.0,
        ))?;
    }
    let data = output.bytes();
    if !(1..=MAX_BLOB).contains(&data.len()) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut pending = PendingFile(create(path)?);
    pending.delete_on_close(true)?;
    write(&mut pending.0, data)?;
    Ok(pending)
}

pub fn load(path: &Path, context: &[u8]) -> io::Result<Secret> {
    let mut file = open(path, None)?;
    let len = regular_file(&file)?.len();
    if !(1..=MAX_BLOB as u64).contains(&len) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut data = vec![0; len as usize];
    file.read_exact(&mut data)?;
    let mut output = Output::default();
    unsafe {
        check(CryptUnprotectData(
            &input(&data)?,
            null_mut(),
            &input(context)?,
            null(),
            null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output.0,
        ))?;
    }
    let mut key = Secret::default();
    let bytes = output.bytes();
    if bytes.len() != key.len() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    key.copy_from_slice(bytes);
    Ok(key)
}
