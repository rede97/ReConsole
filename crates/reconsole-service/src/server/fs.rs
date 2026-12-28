//! Read-only directory RPCs. Validate and enumerate the same open directory:
//! checking a path and then reopening it would race symlink/junction replacement.
use super::dispatch::Reply;
use crate::invalid;
use reconsole_protocol::MAX_REPLY;
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::BinaryHeap;
use std::io;
use std::path::{Path, PathBuf};

#[derive(Serialize)]
struct Entry {
    name: String,
    path: PathBuf,
    r#type: &'static str,
}

impl Entry {
    fn root(path: &str) -> Self {
        Self {
            name: path.into(),
            path: path.into(),
            r#type: "directory",
        }
    }
}

pub(super) fn roots() -> io::Result<Reply> {
    #[derive(Serialize)]
    struct Roots {
        path: &'static str,
        entries: Vec<Entry>,
    }
    Reply::data(Roots {
        path: "",
        entries: os::roots()?,
    })
}

pub(super) fn home() -> io::Result<Reply> {
    Reply::data(json!({"path":home_path()?}))
}

pub(super) fn home_path() -> io::Result<PathBuf> {
    #[cfg(windows)]
    let (_, path) = reconsole_platform_windows::ipc::service_user()?;
    #[cfg(target_os = "linux")]
    let path = crate::platform::account::home()?;
    let text = path
        .to_str()
        .ok_or_else(|| invalid("home directory is not UTF-8"))?;
    os::open(text, false)?;
    Ok(path)
}

#[cfg(windows)]
pub(super) fn open_executable(path: &str) -> io::Result<std::fs::File> {
    use windows_sys::Wdk::Storage::FileSystem::FILE_NON_DIRECTORY_FILE;
    use windows_sys::Win32::Storage::FileSystem::{FILE_EXECUTE, FILE_READ_DATA};

    os::local(path, FILE_EXECUTE | FILE_READ_DATA, FILE_NON_DIRECTORY_FILE)
}

pub(super) fn stat(path: &str) -> io::Result<Reply> {
    os::open(path, false)?;
    Reply::data(json!({"path":path, "type":"directory"}))
}

pub(super) fn list(path: &str, req: &Value) -> io::Result<Reply> {
    #[derive(Serialize)]
    struct Page<'a> {
        path: &'a str,
        entries: &'a [Entry],
        next: Option<&'a str>,
    }
    let limit = match req.get("limit") {
        None => 200,
        Some(n) => n
            .as_u64()
            .filter(|n| (1..=500).contains(n))
            .ok_or_else(|| invalid("limit must be an integer from 1 to 500"))?
            as usize,
    };
    let after = match req.get("after") {
        None => "",
        Some(s) => s
            .as_str()
            .filter(|s| !s.contains('\0'))
            .ok_or_else(|| invalid("after must be a string without NUL"))?,
    };

    // Directory order is unspecified. Retain only the smallest `limit` names
    // past the cursor, never the entire directory or all its absolute paths.
    let dir = os::open(path, true)?;
    let mut names = BinaryHeap::new();
    let mut more = false;
    os::visit(&dir, |name| {
        if name.as_str() <= after {
            return;
        }
        if names.len() < limit {
            names.push(name);
        } else {
            more = true;
            let mut largest = names.peek_mut().unwrap();
            if name < *largest {
                *largest = name;
            }
        }
    })?;

    // A JSON string expands at most sixfold. Account for the parent, child
    // path, name and cursor before constructing any repeated long paths.
    let mut remaining = MAX_REPLY - 64 - 6 * path.len();
    let mut entries = Vec::with_capacity(names.len());
    for name in names.into_sorted_vec() {
        let cost = 64 + 6 * (path.len() + 1 + 3 * name.len());
        if cost > remaining {
            more = true;
            break;
        }
        remaining -= cost;
        entries.push(Entry {
            path: Path::new(path).join(&name),
            name,
            r#type: "directory",
        });
    }
    let next = entries.last().filter(|_| more).map(|e| e.name.as_str());
    Reply::data(Page {
        path,
        entries: &entries,
        next,
    })
}

#[cfg(target_os = "linux")]
mod os {
    use super::*;
    use std::ffi::CString;
    use std::fs::{self, File};
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::fs::OpenOptionsExt;
    use std::path::Component;

    pub(super) fn roots() -> io::Result<Vec<Entry>> {
        open("/", true)?;
        Ok(vec![Entry::root("/")])
    }

    pub(super) fn open(path: &str, list: bool) -> io::Result<File> {
        if !path.starts_with('/') || path.contains('\0') || path.len() >= libc::PATH_MAX as usize {
            return Err(invalid(
                "expected an absolute directory path without NUL and shorter than PATH_MAX",
            ));
        }
        let path = Path::new(path);
        if path.components().any(|c| c == Component::ParentDir) {
            return Err(invalid("parent directory traversal is not allowed"));
        }
        // O_PATH permits traversal of execute-only parents. O_DIRECTORY plus
        // O_NOFOLLOW rejects both ordinary and procfs magic links at every step.
        let mut dir = File::options()
            .read(true)
            .custom_flags(libc::O_PATH | libc::O_DIRECTORY)
            .open("/")?;
        for component in path.components().skip(1) {
            let name = CString::new(component.as_os_str().as_encoded_bytes())?;
            let flags = libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
            let fd = unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), flags) };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            dir = unsafe { File::from_raw_fd(fd) };
        }
        let mode = if list {
            libc::R_OK | libc::X_OK
        } else {
            libc::X_OK
        };
        if unsafe { libc::faccessat(dir.as_raw_fd(), c".".as_ptr(), mode, 0) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(dir)
    }

    pub(super) fn visit(dir: &File, mut add: impl FnMut(String)) -> io::Result<()> {
        // Only the service's pinned descriptor is resolved here, not a client path.
        for entry in fs::read_dir(format!("/proc/self/fd/{}", dir.as_raw_fd()))? {
            let entry = entry?;
            if entry.file_type()?.is_dir()
                && let Ok(name) = entry.file_name().into_string()
            {
                add(name);
            }
        }
        Ok(())
    }
}

#[cfg(windows)]
mod os {
    use super::*;
    use std::fs::File;
    use std::mem::{offset_of, size_of, size_of_val};
    use std::os::windows::fs::MetadataExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle};
    use std::ptr::{null, null_mut};
    use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
    use windows_sys::Wdk::Storage::FileSystem::{
        FILE_DIRECTORY_FILE, FILE_OPEN, FILE_SYNCHRONOUS_IO_NONALERT, NtCreateFile,
    };
    use windows_sys::Win32::Foundation::{
        ERROR_NO_MORE_FILES, OBJ_CASE_INSENSITIVE, OBJ_DONT_REPARSE, RtlNtStatusToDosError,
        UNICODE_STRING,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_ID_BOTH_DIR_INFO,
        FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE, FILE_TRAVERSE, FileIdBothDirectoryInfo, GetFileInformationByHandleEx,
        GetLogicalDrives, QueryDosDeviceW, SYNCHRONIZE,
    };
    use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

    pub(super) fn roots() -> io::Result<Vec<Entry>> {
        let drives = unsafe { GetLogicalDrives() };
        if drives == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut entries = Vec::new();
        for drive in b'A'..=b'Z' {
            if drives & (1 << (drive - b'A')) != 0 {
                let root = format!("{}:\\", drive as char);
                if open(&root, true).is_ok() {
                    entries.push(Entry::root(&root));
                }
            }
        }
        Ok(entries)
    }

    fn valid_name(name: &str) -> bool {
        if name.is_empty()
            || name.ends_with(['.', ' '])
            || name.contains(['<', '>', ':', '"', '/', '\\', '|', '?', '*'])
            || name.bytes().any(|b| b < 32)
        {
            return false;
        }
        let stem = name.split('.').next().unwrap().trim_end_matches(' ');
        if ["CON", "NUL", "AUX", "PRN", "CONIN$", "CONOUT$", "CLOCK$"]
            .iter()
            .any(|device| stem.eq_ignore_ascii_case(device))
        {
            return false;
        }
        !stem.get(..3).is_some_and(|prefix| {
            (prefix.eq_ignore_ascii_case("COM") || prefix.eq_ignore_ascii_case("LPT"))
                && matches!(
                    &stem[3..],
                    "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                )
        })
    }

    // Query the DOS device link without opening the drive. Use the resulting
    // local volume directly, so neither mapped drives nor a changed mapping
    // can redirect the subsequent open to a network provider.
    fn local_volume(drive: u8) -> io::Result<String> {
        let drive = [drive.to_ascii_uppercase() as u16, b':' as u16, 0];
        let mut targets = [0u16; 1024];
        let len =
            unsafe { QueryDosDeviceW(drive.as_ptr(), targets.as_mut_ptr(), targets.len() as u32) };
        if len == 0 {
            return Err(io::Error::last_os_error());
        }
        let first = targets[..len as usize].split(|c| *c == 0).next().unwrap();
        let volume = String::from_utf16(first).map_err(|_| invalid("invalid drive mapping"))?;
        if ![
            r"\Device\HarddiskVolume",
            r"\Device\CdRom",
            r"\Device\Floppy",
            r"\Device\Ramdisk",
        ]
        .iter()
        .any(|prefix| {
            volume.strip_prefix(prefix).is_some_and(|suffix| {
                !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit())
            })
        }) {
            return Err(invalid("expected a local volume"));
        }
        Ok(volume)
    }

    pub(super) fn open(path: &str, list: bool) -> io::Result<File> {
        let access = FILE_TRAVERSE | if list { FILE_LIST_DIRECTORY } else { 0 };
        local(path, access, FILE_DIRECTORY_FILE)
    }

    pub(super) fn local(path: &str, access: u32, kind: u32) -> io::Result<File> {
        let [drive, b':', b'/' | b'\\', ..] = path.as_bytes() else {
            return Err(invalid("expected an absolute drive path"));
        };
        if !drive.is_ascii_alphabetic()
            || path[3..]
                .split_terminator(['/', '\\'])
                .any(|s| !valid_name(s))
        {
            return Err(invalid("invalid directory path or device name"));
        }
        let volume = local_volume(*drive)?;
        let mut native: Vec<u16> = volume
            .encode_utf16()
            .chain(
                path[2..]
                    .encode_utf16()
                    .map(|c| if c == b'/' as u16 { b'\\' as u16 } else { c }),
            )
            .collect();
        let len = u16::try_from(size_of_val(native.as_slice()))
            .map_err(|_| invalid("directory path too long"))?;
        let name = UNICODE_STRING {
            Length: len,
            MaximumLength: len,
            Buffer: native.as_mut_ptr(),
        };
        let attributes = OBJECT_ATTRIBUTES {
            Length: size_of::<OBJECT_ATTRIBUTES>() as u32,
            ObjectName: &name,
            Attributes: OBJ_CASE_INSENSITIVE | OBJ_DONT_REPARSE,
            ..Default::default()
        };
        let access = SYNCHRONIZE | FILE_READ_ATTRIBUTES | access;
        let mut handle = null_mut();
        // FILE_OPEN only, and OBJ_DONT_REPARSE covers intermediate components
        // (FILE_FLAG_OPEN_REPARSE_POINT alone only protects the final one).
        let status = unsafe {
            NtCreateFile(
                &mut handle,
                access,
                &attributes,
                &mut IO_STATUS_BLOCK::default(),
                null(),
                0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                FILE_OPEN,
                kind | FILE_SYNCHRONOUS_IO_NONALERT,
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
        if file.metadata()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(invalid("directory reparse points are not allowed"));
        }
        Ok(file)
    }

    pub(super) fn visit(dir: &File, mut add: impl FnMut(String)) -> io::Result<()> {
        #[repr(align(8))]
        struct Buffer([u16; 8192]);
        let mut buffer = Buffer([0; 8192]);
        loop {
            let ok = unsafe {
                GetFileInformationByHandleEx(
                    dir.as_raw_handle(),
                    FileIdBothDirectoryInfo,
                    buffer.0.as_mut_ptr().cast(),
                    size_of_val(&buffer) as u32,
                )
            };
            if ok == 0 {
                let error = io::Error::last_os_error();
                if error.raw_os_error() == Some(ERROR_NO_MORE_FILES as i32) {
                    return Ok(());
                }
                return Err(error);
            }
            let mut record = &buffer.0[..];
            loop {
                if size_of_val(record) < size_of::<FILE_ID_BOTH_DIR_INFO>() {
                    return Err(invalid("short directory record"));
                }
                // The API returns byte offsets into a buffer of variable-size
                // records. Read just the fixed header, then bound the UTF-16 tail.
                let info = unsafe {
                    record
                        .as_ptr()
                        .cast::<FILE_ID_BOTH_DIR_INFO>()
                        .read_unaligned()
                };
                if info.FileAttributes & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT)
                    == FILE_ATTRIBUTE_DIRECTORY
                {
                    let start = offset_of!(FILE_ID_BOTH_DIR_INFO, FileName) / 2;
                    let units = record
                        .get(start..start + info.FileNameLength as usize / 2)
                        .ok_or_else(|| invalid("invalid directory name length"))?;
                    if let Ok(name) = String::from_utf16(units)
                        && valid_name(&name)
                    {
                        add(name);
                    }
                }
                if info.NextEntryOffset == 0 {
                    break;
                }
                record = record
                    .get(info.NextEntryOffset as usize / 2..)
                    .ok_or_else(|| invalid("invalid directory record offset"))?;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn data(reply: Reply) -> Value {
        let Reply::Data(bytes) = reply else {
            panic!("expected data")
        };
        serde_json::from_slice::<Value>(&bytes).unwrap()["ok"].take()
    }

    #[test]
    fn lists_only_directories_and_resumes_after_the_last_name() -> io::Result<()> {
        let mut suffix = [0; 16];
        getrandom::fill(&mut suffix).map_err(|e| io::Error::other(e.to_string()))?;
        let suffix = u128::from_le_bytes(suffix);
        let root = std::env::temp_dir().join(format!("reconsole-fs-{suffix:032x}"));
        fs::create_dir(&root)?;
        let path = root.to_str().unwrap();
        for name in ["中", "aa", "Z"] {
            fs::create_dir(root.join(name))?;
        }
        let file = root.join("A");
        fs::write(&file, b"private")?;
        let link = root.join("B");
        #[cfg(target_os = "linux")]
        std::os::unix::fs::symlink(root.join("aa"), &link)?;
        #[cfg(windows)]
        if let Err(e) = std::os::windows::fs::symlink_dir(root.join("aa"), &link)
            && e.raw_os_error() != Some(1314)
        {
            return Err(e);
        }
        assert_eq!(data(stat(path)?), json!({"path":path, "type":"directory"}));
        let first = data(list(path, &json!({"limit":2}))?);
        assert_eq!(
            first,
            json!({"path":path, "entries":[
            {"name":"Z","path":root.join("Z"),"type":"directory"},
            {"name":"aa","path":root.join("aa"),"type":"directory"}
        ], "next":"aa"})
        );
        let last = data(list(path, &json!({"after":first["next"]}))?);
        assert_eq!(
            last,
            json!({"path":path, "entries":[
            {"name":"中","path":root.join("中"),"type":"directory"}
        ], "next":null})
        );
        fs::create_dir(root.join("aa").join("nested"))?;
        for invalid in [
            file,
            root.join("missing"),
            root.join("aa").join(".."),
            link.join("nested"),
            link,
        ] {
            let invalid = invalid.to_str().unwrap();
            assert!(stat(invalid).is_err());
            assert!(list(invalid, &json!({})).is_err());
        }
        fs::remove_dir_all(root)
    }

    #[test]
    fn rejects_invalid_paths_and_page_arguments() -> io::Result<()> {
        for path in ["", ".", "..", "relative", "relative/dir"] {
            assert!(stat(path).is_err());
            assert!(list(path, &json!({})).is_err());
        }
        let roots = data(roots()?);
        assert_eq!(roots["path"], "");
        let root = &roots["entries"][0];
        assert_eq!(root["type"], "directory");
        let path = root["path"].as_str().unwrap();
        #[cfg(target_os = "linux")]
        assert_eq!(path, "/");
        assert!(stat(&format!("{path}\0")).is_err());
        for req in [
            json!({"limit":0}),
            json!({"limit":501}),
            json!({"limit":1.5}),
            json!({"limit":"1"}),
            json!({"after":false}),
            json!({"after":"\0"}),
        ] {
            assert!(list(path, &req).is_err());
        }
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn rejects_network_device_stream_and_ambiguous_paths() {
        for path in [
            r"\\server\share",
            r"//server/share",
            r"\\?\C:\",
            r"\\.\pipe\name",
            r"C:relative",
            r"C:\dir:stream",
            r"C:\NUL.txt",
            r"C:\LPT¹",
            r"C:\.. ",
            r"C:/dir/../",
        ] {
            assert_eq!(
                stat(path).err().unwrap().kind(),
                io::ErrorKind::InvalidInput
            );
        }
    }
}
