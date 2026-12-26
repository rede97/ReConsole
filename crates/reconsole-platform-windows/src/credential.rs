//! User DPAPI credentials and logon-bound host capabilities. Use a trusted local parent directory: the
//! final component is opened without following links, not the directory chain.

use std::fs::{File, Metadata};
use std::io::{self, Read, Write};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::MetadataExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::path::{Path, absolute};
use std::ptr::{null, null_mut};

use crate::ipc::{Security, check};
use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, INVALID_HANDLE_VALUE, LocalFree};
use windows_sys::Win32::Security::Cryptography::{
    CRYPT_INTEGER_BLOB, CRYPTPROTECT_LOCAL_MACHINE, CRYPTPROTECT_UI_FORBIDDEN,
    CRYPTPROTECTMEMORY_SAME_LOGON, CryptProtectData, CryptProtectMemory, CryptUnprotectData,
    CryptUnprotectMemory,
};
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::Storage::FileSystem::{
    CREATE_NEW, CreateFileW, DELETE, FILE_ATTRIBUTE_DEVICE, FILE_ATTRIBUTE_REPARSE_POINT,
    FILE_DISPOSITION_INFO, FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_READ, FILE_GENERIC_WRITE,
    FILE_NAME_OPENED, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_TYPE_DISK,
    FileDispositionInfo, GetDriveTypeW, GetFileType, GetFinalPathNameByHandleW,
    GetVolumeInformationByHandleW, OPEN_EXISTING, SECURITY_ANONYMOUS, SECURITY_SQOS_PRESENT,
    SetFileInformationByHandle, VOLUME_NAME_GUID,
};
use windows_sys::Win32::System::SystemServices::FILE_PERSISTENT_ACLS;
use windows_sys::Win32::System::WindowsProgramming::{DRIVE_FIXED, DRIVE_RAMDISK, DRIVE_REMOVABLE};
use zeroize::{Zeroize, Zeroizing};

/// A session capability that is zeroized when dropped.
pub type Secret = Zeroizing<[u8; 32]>;

/// Generate a fresh capability using the system random source.
pub fn generate_key() -> io::Result<Secret> {
    let mut key = Secret::default();
    getrandom::fill(&mut key[..]).map_err(|e| io::Error::other(e.to_string()))?;
    Ok(key)
}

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

enum Access<'a> {
    Create(&'a SECURITY_ATTRIBUTES),
    ReadHost,
    ReadDevice,
}

fn open(path: &Path, access: Access<'_>) -> io::Result<File> {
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
    let (access, share, disposition, security) = match access {
        Access::Create(security) => (
            FILE_GENERIC_WRITE | FILE_READ_ATTRIBUTES | DELETE,
            0,
            CREATE_NEW,
            std::ptr::from_ref(security),
        ),
        // A concurrent registry sweep may unlink a confirmed-exited host's
        // capability. The reader still owns the original handle, not its path.
        Access::ReadHost => (
            FILE_GENERIC_READ,
            FILE_SHARE_READ | FILE_SHARE_DELETE,
            OPEN_EXISTING,
            null(),
        ),
        Access::ReadDevice => (FILE_GENERIC_READ, FILE_SHARE_READ, OPEN_EXISTING, null()),
    };
    let handle = unsafe {
        CreateFileW(
            name.as_ptr(),
            access,
            share,
            security,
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

/// A deliberately selected installation uses the same local, non-reparse
/// file policy as device credentials, without loading the executable bytes.
pub(super) fn open_local_image(path: &Path) -> io::Result<File> {
    let file = open(path, Access::ReadDevice)?;
    regular_file(&file)?;
    Ok(file)
}

fn create(path: &Path) -> io::Result<File> {
    let security = Security::owner_only()?;
    open(path, Access::Create(&security.attributes()))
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

/// An exclusively created credential awaiting successful startup or enrollment.
/// Windows deletes it on close, even on process exit, until [`Self::persist`].
#[must_use = "dropping the pending file rolls back credential creation"]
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

    /// Commit the credential and release its exclusive file handle.
    pub fn persist(self) -> io::Result<()> {
        self.delete_on_close(false)
    }
}

fn protect(key: &Secret, context: &[u8], flags: u32) -> io::Result<Output> {
    let mut output = Output::default();
    unsafe {
        check(CryptProtectData(
            &input(&key[..])?,
            null(),
            &input(context)?,
            null(),
            null(),
            CRYPTPROTECT_UI_FORBIDDEN | flags,
            &mut output.0,
        ))?;
    }
    Ok(output)
}

// SSH public-key logons may have no profile DPAPI master key. Protect
// the capability for this exact logon before sealing that ciphertext in
// an authenticated machine-DPAPI envelope. Never store a machine-readable
// plaintext capability. This scope matches the v1 host's logon SID.
const LOGON_MAGIC: &[u8] = b"RC-LOGON-1\0";

/// Exclusively create a private host credential, bound to the namespace
/// context. Without user DPAPI, recovery requires the original Windows logon.
pub fn save_host(path: &Path, key: &Secret, context: &[u8]) -> io::Result<()> {
    let pending = match protect(key, context, 0) {
        Ok(encrypted) => store(path, encrypted, false)?,
        Err(e) if e.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) => {
            let mut key = key.clone();
            wrap_logon(&mut key)?;
            let encrypted = protect(&key, context, CRYPTPROTECT_LOCAL_MACHINE)?;
            store(path, encrypted, true)?
        }
        Err(e) => return Err(e),
    };
    pending.persist()
}

fn wrap_logon(key: &mut Secret) -> io::Result<()> {
    unsafe {
        check(CryptProtectMemory(
            key.as_mut_ptr().cast(),
            key.len() as u32,
            CRYPTPROTECTMEMORY_SAME_LOGON,
        ))
    }
}

/// Stage a new user-DPAPI credential without replacing an existing file.
/// For a direct host, use the namespace prefix as `context` and commit only
/// after startup. Unlike [`save_host`], this requires user DPAPI.
pub fn save(path: &Path, key: &Secret, context: &[u8]) -> io::Result<PendingFile> {
    store(path, protect(key, context, 0)?, false)
}

fn store(path: &Path, mut output: Output, logon: bool) -> io::Result<PendingFile> {
    let data = output.bytes();
    if !(1..=MAX_BLOB).contains(&data.len()) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut pending = PendingFile(create(path)?);
    pending.delete_on_close(true)?;
    if logon {
        pending.0.write_all(LOGON_MAGIC)?;
    }
    write(&mut pending.0, data)?;
    Ok(pending)
}

/// Load a host capability with the same context passed to [`save_host`].
pub fn load_host(path: &Path, context: &[u8]) -> io::Result<Secret> {
    load(path, context, true)
}

pub(super) fn load(path: &Path, context: &[u8], host: bool) -> io::Result<Secret> {
    let mut file = open(
        path,
        if host {
            Access::ReadHost
        } else {
            Access::ReadDevice
        },
    )?;
    let len = regular_file(&file)?.len();
    if !(1..=MAX_BLOB as u64).contains(&len) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut data = vec![0; len as usize];
    file.read_exact(&mut data)?;
    drop(file);
    let wrapped = host && data.starts_with(LOGON_MAGIC);
    let blob = if wrapped {
        &data[LOGON_MAGIC.len()..]
    } else {
        &data[..]
    };
    let mut output = Output::default();
    unsafe {
        check(CryptUnprotectData(
            &input(blob)?,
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
    if wrapped {
        unsafe {
            check(CryptUnprotectMemory(
                key.as_mut_ptr().cast(),
                key.len() as u32,
                CRYPTPROTECTMEMORY_SAME_LOGON,
            ))?;
        }
    }
    Ok(key)
}

#[test]
fn collecting_an_exited_host_does_not_race_a_status_reader() -> io::Result<()> {
    let path = std::env::temp_dir().join(format!("rc-reader-{}.rckey", std::process::id()));
    save_host(&path, &generate_key()?, b"test-reader")?;
    let mut reader = open(&path, Access::ReadHost)?;
    std::fs::remove_file(&path)?;
    let mut data = Vec::new();
    reader.read_to_end(&mut data)?;
    assert!(!data.is_empty());
    drop(reader);
    assert!(!path.try_exists()?);
    Ok(())
}
