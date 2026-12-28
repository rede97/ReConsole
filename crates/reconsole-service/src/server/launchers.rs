//! Read-only launcher suggestions. Never run a candidate, source a shell startup
//! file, or substitute a detected path into a saved command.
use super::{dispatch::Reply, fs};
use crate::invalid;
use reconsole::Profile;
use serde::Serialize;
use serde_json::Value;
use std::env;
use std::io;
use std::path::{Component, Path, PathBuf};

#[cfg(target_os = "linux")]
const PROGRAMS: &[(&str, &str)] = &[
    ("Bash", "bash"),
    ("Zsh", "zsh"),
    ("fish", "fish"),
    ("sh", "sh"),
    ("omp", "omp"),
];
#[cfg(windows)]
const PROGRAMS: &[(&str, &str)] = &[
    ("Command Prompt", "cmd.exe"),
    ("PowerShell", "powershell.exe"),
    ("pwsh", "pwsh.exe"),
    ("omp", "omp.exe"),
];

pub(super) fn list(req: &Value, saved: Vec<Profile>) -> io::Result<Reply> {
    match req.get("launcher") {
        None | Some(Value::Bool(false)) => return Reply::data(saved),
        Some(Value::Bool(true)) => {}
        _ => return Err(invalid("launcher must be a boolean")),
    }
    #[derive(Serialize)]
    struct Catalog {
        home: PathBuf,
        history: bool,
        login: Option<Profile>,
        saved: Vec<Profile>,
        discovered: Vec<Profile>,
    }
    let home = fs::home_path()?;
    let mut dirs = search_dirs(&home, env::var_os("PATH").as_deref());
    #[cfg(target_os = "linux")]
    let login = {
        dirs.extend(["/usr/local/bin", "/usr/bin", "/bin"].map(PathBuf::from));
        default_shell(login_shell())
    };
    #[cfg(windows)]
    let login = {
        if let Some(system) = system_directory() {
            dirs.insert(0, system.join(r"WindowsPowerShell\v1.0"));
            dirs.insert(0, system);
        }
        if let Some(programs) = env::var_os("ProgramFiles") {
            dirs.push(Path::new(&programs).join(r"PowerShell\7"));
        }
        None
    };
    let discovered = discover(&saved, login.as_ref(), &dirs);
    Reply::data(Catalog {
        home,
        history: cfg!(windows),
        login,
        saved,
        discovered,
    })
}

fn safe_path(path: &Path) -> bool {
    if !path.is_absolute() || path.components().any(|c| c == Component::ParentDir) {
        return false;
    }
    #[cfg(windows)]
    {
        let Some(Component::Prefix(prefix)) = path.components().next() else {
            return false;
        };
        if !matches!(prefix.kind(), std::path::Prefix::Disk(_)) {
            return false;
        }
    }
    path.to_str()
        .is_some_and(|p| !p.starts_with("//") && !p.contains(char::is_control))
}

fn search_dirs(home: &Path, path: Option<&std::ffi::OsStr>) -> Vec<PathBuf> {
    let mut dirs: Vec<_> = path
        .into_iter()
        .flat_map(env::split_paths)
        .filter(|p| safe_path(p))
        .collect();
    for dir in [
        ".local/bin",
        ".bun/bin",
        "bin",
        ".cargo/bin",
        ".npm-global/bin",
    ] {
        dirs.push(home.join(dir));
    }
    #[cfg(windows)]
    for dir in ["AppData/Roaming/npm", "scoop/shims", ".dotnet/tools"] {
        dirs.push(home.join(dir));
    }
    dirs
}

// Keep the account shell independent of aliases. A saved profile called
// "Bash" may launch something else and must never replace the default.
#[cfg(target_os = "linux")]
fn default_shell(login: Option<PathBuf>) -> Option<Profile> {
    let path = login
        .filter(|p| safe_path(p))
        .and_then(|p| p.into_os_string().into_string().ok())
        .filter(|path| {
            !matches!(path.rsplit('/').next(), Some("false" | "true" | "nologin"))
                && executable(path)
        })
        .or_else(|| executable("/bin/sh").then(|| "/bin/sh".into()))?;
    let program = Path::new(&path).file_name()?.to_str()?;
    let alias = PROGRAMS
        .iter()
        .find(|(_, name)| *name == program)
        .map_or(program, |(alias, _)| *alias);
    let name = if alias.chars().count() > 64 || alias.trim() != alias {
        "Login shell"
    } else {
        alias
    };
    Some(Profile {
        name: name.into(),
        command: vec![path],
    })
}

fn discover(saved: &[Profile], login: Option<&Profile>, dirs: &[PathBuf]) -> Vec<Profile> {
    let mut found = Vec::new();
    for &(alias, program) in PROGRAMS {
        if login.is_some_and(|shell| shell.matches(alias)) {
            continue;
        }
        let paths = dirs.iter().map(|d| d.join(program));
        suggest(saved, &mut found, alias, paths);
    }
    found
}

fn suggest(
    saved: &[Profile],
    found: &mut Vec<Profile>,
    alias: &str,
    mut paths: impl Iterator<Item = PathBuf>,
) {
    if saved.iter().any(|p| p.matches(alias)) {
        return;
    }
    if let Some(program) = paths.find_map(|p| {
        let path = p.into_os_string().into_string().ok()?;
        executable(&path).then_some(path)
    }) {
        found.push(Profile {
            name: alias.into(),
            command: vec![program],
        });
    }
}

// An optional preference only. The account database is authoritative, not a
// SHELL variable inherited from a bridge or a transient systemd service.
#[cfg(target_os = "linux")]
fn login_shell() -> Option<PathBuf> {
    use std::ffi::CStr;
    let mut buf = [0; 16384];
    let mut pwd = std::mem::MaybeUninit::<libc::passwd>::uninit();
    let mut result = std::ptr::null_mut();
    // The returned passwd fields point into buf and must be copied before return.
    unsafe {
        let err = libc::getpwuid_r(
            libc::geteuid(),
            pwd.as_mut_ptr(),
            buf.as_mut_ptr(),
            buf.len(),
            &mut result,
        );
        if err != 0 || result.is_null() || (*result).pw_shell.is_null() {
            return None;
        }
        Some(CStr::from_ptr((*result).pw_shell).to_str().ok()?.into())
    }
}

#[cfg(target_os = "linux")]
fn executable(path: &str) -> bool {
    // access also checks ACLs, directory traversal and noexec mounts. The
    // service requires equal real and effective IDs in account::home().
    Path::new(path).is_file()
        && std::ffi::CString::new(path)
            .is_ok_and(|p| unsafe { libc::access(p.as_ptr(), libc::X_OK) == 0 })
}

#[cfg(windows)]
fn system_directory() -> Option<PathBuf> {
    use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;
    let mut buf = [0; 260];
    let n = unsafe { GetSystemDirectoryW(buf.as_mut_ptr(), buf.len() as u32) } as usize;
    if n == 0 || n >= buf.len() {
        return None;
    }
    String::from_utf16(&buf[..n]).ok().map(PathBuf::from)
}

#[cfg(windows)]
fn executable(path: &str) -> bool {
    use std::io::{Read, Seek, SeekFrom};
    // Check the same local, execute-accessible file opened without following
    // reparse points. An .exe extension alone is not a runnable PE image.
    let Ok(mut file) = fs::open_executable(path) else {
        return false;
    };
    let mut dos = [0; 64];
    if file.read_exact(&mut dos).is_err() || &dos[..2] != b"MZ" {
        return false;
    }
    let offset = u32::from_le_bytes(dos[60..].try_into().unwrap());
    let mut pe = [0; 24];
    file.seek(SeekFrom::Start(offset.into())).is_ok()
        && file.read_exact(&mut pe).is_ok()
        && &pe[..4] == b"PE\0\0"
        && u16::from_le_bytes([pe[22], pe[23]]) & 0x2002 == 2 // executable, not a DLL
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;

    #[test]
    fn plain_list_preserves_saved_commands_and_launcher_requires_a_boolean() {
        let saved = Profile {
            name: "BaSh".into(),
            command: vec!["custom".into(), "".into(), "two words".into()],
        };
        for req in [json!({}), json!({"launcher": false})] {
            let Reply::Data(bytes) = list(&req, vec![saved.clone()]).unwrap() else {
                panic!("expected data")
            };
            let reply: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(reply, json!({"ok": [saved]}));
        }
        for bad in [Value::Null, json!(1), json!("true"), json!({})] {
            assert!(list(&json!({"launcher": bad}), vec![]).is_err());
        }
    }

    fn fixture() -> io::Result<PathBuf> {
        let mut bytes = [0; 16];
        getrandom::fill(&mut bytes).map_err(|e| io::Error::other(e.to_string()))?;
        let suffix = u128::from_le_bytes(bytes);
        let home = env::temp_dir().join(format!("reconsole-launchers-{suffix:032x}"));
        fs::create_dir(&home)?;
        Ok(home)
    }

    #[test]
    fn path_never_searches_the_working_directory_or_share() {
        for path in [
            "",
            ".",
            "bin",
            "../bin",
            "//server/share",
            r"\\server\share",
        ] {
            assert!(!safe_path(Path::new(path)));
        }
        assert!(!safe_path(&env::temp_dir().join("../bin")));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn absent_or_unusable_login_shell_uses_system_sh() {
        for login in [
            None,
            Some("relative".into()),
            Some("/bin/false".into()),
            Some("/not/a/shell".into()),
        ] {
            assert_eq!(default_shell(login).unwrap().command, ["/bin/sh"]);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn login_precedes_path_and_local_omp_needs_no_shell_probe() -> io::Result<()> {
        use std::os::unix::fs::PermissionsExt;

        let home = fixture()?;
        let login = home.join("fish");
        let local = home.join(".local/bin");
        let bun = home.join(".bun/bin");
        let bin = home.join("path");
        for dir in [&local, &bun, &bin] {
            fs::create_dir_all(dir)?;
        }
        for file in [
            login.clone(),
            bin.join("fish"),
            bin.join("bash"),
            local.join("omp"),
            bun.join("omp"),
        ] {
            fs::write(&file, b"#!/bin/sh\n: > \"$0.probed\"\n")?;
            fs::set_permissions(&file, fs::Permissions::from_mode(0o700))?;
        }
        fs::write(bin.join("omp"), b"not executable")?;
        fs::set_permissions(bin.join("omp"), fs::Permissions::from_mode(0o600))?;
        fs::create_dir(bin.join("sh"))?;
        let dirs = search_dirs(&home, Some(bin.as_os_str()));
        let default = default_shell(Some(login.clone())).unwrap();
        assert_eq!(json!(default), json!({"name":"fish", "command":[login]}));
        let found = discover(&[], Some(&default), &dirs);
        assert_eq!(
            json!(found),
            json!([
                {"name":"Bash", "command":[bin.join("bash")]},
                {"name":"omp", "command":[local.join("omp")]}
            ])
        );
        let saved = Profile {
            name: "baSH".into(),
            command: vec!["/custom/shell".into(), "-l".into()],
        };
        fs::remove_file(local.join("omp"))?;
        assert_eq!(
            json!(discover(&[saved], None, &dirs)),
            json!([
                {"name":"fish", "command":[bin.join("fish")]},
                {"name":"omp", "command":[bun.join("omp")]}
            ])
        );
        for dir in [&home, &local, &bun, &bin] {
            for entry in fs::read_dir(dir)? {
                assert_ne!(
                    entry?.path().extension(),
                    Some(std::ffi::OsStr::new("probed"))
                );
            }
        }
        fs::remove_dir_all(home)
    }

    #[cfg(windows)]
    #[test]
    fn windows_skips_directories_and_non_images_named_exe() -> io::Result<()> {
        let home = fixture()?;
        fs::write(home.join("omp.exe"), b"not a program")?;
        fs::create_dir(home.join("pwsh.exe"))?;
        let system = system_directory().unwrap();
        let mut dirs = search_dirs(&home, Some(home.as_os_str()));
        dirs.push(system.clone());
        let found = discover(&[], None, &dirs);
        let cmd = system.join("cmd.exe");
        assert!(
            found
                .iter()
                .any(|p| p.matches("Command Prompt") && Path::new(&p.command[0]) == cmd)
        );
        assert!(
            found
                .iter()
                .all(|p| !Path::new(&p.command[0]).starts_with(&home))
        );
        fs::remove_dir_all(home)
    }
}
