use super::unsafe_path;
use crate::platform::ipc::{check, service_user};
use std::ffi::CString;
use std::fs::File;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::path::{Component, Path, Prefix};
use std::ptr::{null, null_mut};
use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
use windows_sys::Wdk::Storage::FileSystem::{
    FILE_DIRECTORY_FILE, FILE_NON_DIRECTORY_FILE, FILE_OPEN, FILE_OPEN_IF, FILE_OPEN_REPARSE_POINT,
    FILE_SYNCHRONOUS_IO_NONALERT, NtCreateFile,
};
use windows_sys::Win32::Foundation::{
    LocalFree, OBJ_CASE_INSENSITIVE, OBJ_DONT_REPARSE, RtlNtStatusToDosError, UNICODE_STRING,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorA, GetSecurityInfo, SDDL_REVISION_1,
    SE_FILE_OBJECT,
};
use windows_sys::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACE_HEADER, DACL_SECURITY_INFORMATION, EqualSid, GetAce,
    GetSecurityDescriptorOwner, INHERIT_ONLY_ACE, IsWellKnownSid, OWNER_SECURITY_INFORMATION,
    PSECURITY_DESCRIPTOR, PSID, WinBuiltinAdministratorsSid, WinLocalSystemSid,
};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_EXECUTE, FILE_GENERIC_READ, FILE_GENERIC_WRITE,
    FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE, GetFileInformationByHandle,
};
use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;
use windows_sys::Win32::System::SystemServices::{ACCESS_ALLOWED_ACE_TYPE, ACCESS_DENIED_ACE_TYPE};

struct Descriptor(PSECURITY_DESCRIPTOR);

impl Drop for Descriptor {
    fn drop(&mut self) {
        unsafe { LocalFree(self.0) };
    }
}

impl Descriptor {
    // Protected at creation, even if the profile normally inherits other ACEs.
    fn private(sid: &str) -> io::Result<Self> {
        let sddl = CString::new(format!(
            "O:{sid}D:P(A;OICI;FA;;;{sid})(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)"
        ))?;
        let mut sd = null_mut();
        check(unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorA(
                sddl.as_ptr().cast(),
                SDDL_REVISION_1,
                &mut sd,
                null_mut(),
            )
        })?;
        Ok(Self(sd))
    }

    fn verify(&self, file: &File, profile: bool) -> io::Result<()> {
        let mut owner = null_mut();
        let mut acl = null_mut();
        let mut sd = null_mut();
        let status = unsafe {
            GetSecurityInfo(
                file.as_raw_handle(),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                &mut owner,
                null_mut(),
                &mut acl,
                null_mut(),
                &mut sd,
            )
        };
        if status != 0 {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
        // GetSecurityInfo returns the owner SID and DACL inside this allocation.
        let _descriptor = Descriptor(sd);
        let mut user = null_mut();
        check(unsafe { GetSecurityDescriptorOwner(self.0, &mut user, &mut 0) })?;
        let trusted = |sid: PSID| unsafe {
            EqualSid(user, sid) != 0
                || IsWellKnownSid(sid, WinLocalSystemSid) != 0
                || IsWellKnownSid(sid, WinBuiltinAdministratorsSid) != 0
        };
        if acl.is_null()
            || owner.is_null()
            || !trusted(owner)
            || (!profile && unsafe { EqualSid(user, owner) } == 0)
        {
            return Err(unsafe_path());
        }
        for index in 0..unsafe { (*acl).AceCount } {
            let mut raw = null_mut();
            check(unsafe { GetAce(acl, index.into(), &mut raw) })?;
            let header = unsafe { *raw.cast::<ACE_HEADER>() };
            if u32::from(header.AceFlags) & INHERIT_ONLY_ACE != 0
                || u32::from(header.AceType) == ACCESS_DENIED_ACE_TYPE
            {
                continue;
            }
            // Reject unfamiliar grant types instead of guessing their layout.
            if u32::from(header.AceType) != ACCESS_ALLOWED_ACE_TYPE {
                return Err(unsafe_path());
            }
            let ace = raw.cast::<ACCESS_ALLOWED_ACE>();
            let sid = unsafe { (&raw mut (*ace).SidStart).cast() };
            let read_only =
                unsafe { (*ace).Mask } & !(FILE_GENERIC_READ | FILE_GENERIC_EXECUTE) == 0;
            if !trusted(sid) && !(profile && read_only) {
                return Err(unsafe_path());
            }
        }
        Ok(())
    }
}

// RootDirectory pins the parent. OBJ_DONT_REPARSE also rejects junctions in
// intermediate components of a relocated profile. Never truncate an existing file.
fn child(
    parent: &File,
    path: &Path,
    directory: bool,
    create: Option<&Descriptor>,
) -> io::Result<File> {
    let mut wide: Vec<_> = path.as_os_str().encode_wide().collect();
    let len = u16::try_from(size_of_val(wide.as_slice())).map_err(|_| unsafe_path())?;
    let name = UNICODE_STRING {
        Length: len,
        MaximumLength: len,
        Buffer: wide.as_mut_ptr(),
    };
    let attributes = OBJECT_ATTRIBUTES {
        Length: size_of::<OBJECT_ATTRIBUTES>() as u32,
        RootDirectory: parent.as_raw_handle(),
        ObjectName: &name,
        Attributes: OBJ_CASE_INSENSITIVE | OBJ_DONT_REPARSE,
        SecurityDescriptor: create.map_or(null(), |sd| sd.0.cast()),
        SecurityQualityOfService: null(),
    };
    let (kind, access) = if directory {
        (FILE_DIRECTORY_FILE, FILE_GENERIC_READ)
    } else {
        (
            FILE_NON_DIRECTORY_FILE,
            FILE_GENERIC_READ | FILE_GENERIC_WRITE,
        )
    };
    let mut handle = null_mut();
    let status = unsafe {
        NtCreateFile(
            &mut handle,
            access,
            &attributes,
            &mut IO_STATUS_BLOCK::default(),
            null(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            if create.is_some() {
                FILE_OPEN_IF
            } else {
                FILE_OPEN
            },
            kind | FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT,
            null(),
            0,
        )
    };
    if status < 0 {
        return Err(io::Error::from_raw_os_error(
            unsafe { RtlNtStatusToDosError(status) } as i32,
        ));
    }
    let file = unsafe { File::from_raw_handle(handle) };
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    check(unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) })?;
    if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || (!directory && info.nNumberOfLinks != 1)
    {
        return Err(unsafe_path());
    }
    Ok(file)
}

pub(super) fn open() -> io::Result<File> {
    // This checks token elevation and resolves the profile from the process
    // token, not USERPROFILE. Never use ProgramData or administrator key files.
    let (sid, home) = service_user()?;
    open_at(&home, &Descriptor::private(&sid)?)
}

fn open_at(home: &Path, private: &Descriptor) -> io::Result<File> {
    if !home.is_absolute()
        || home.parent().is_none()
        || !matches!(home.components().next(), Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::Disk(_)))
    {
        return Err(unsafe_path());
    }
    let root = home.ancestors().last().ok_or_else(unsafe_path)?;
    let drive = File::options()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(root)?;
    let relative = home.strip_prefix(root).map_err(|_| unsafe_path())?;
    let profile = child(&drive, relative, true, None)?;
    private.verify(&profile, true)?;
    let ssh = child(&profile, Path::new(".ssh"), true, Some(private))?;
    private.verify(&ssh, false)?;
    let file = child(&ssh, Path::new("authorized_keys"), false, Some(private))?;
    private.verify(&file, false)?;
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::super::tests::Temp;
    use super::*;
    use std::fs;
    use std::io::ErrorKind;

    #[test]
    fn rejects_multiple_links_even_for_user_owned_files() {
        let temp = Temp::new();
        let file = temp.0.join("keys");
        fs::write(&file, b"original").unwrap();
        let dir = File::options()
            .read(true)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(&temp.0)
            .unwrap();
        let open = || child(&dir, Path::new("keys"), false, None);
        drop(open().unwrap());
        fs::hard_link(file, temp.0.join("alias")).unwrap();
        assert_eq!(open().unwrap_err().kind(), ErrorKind::PermissionDenied);
    }
}
