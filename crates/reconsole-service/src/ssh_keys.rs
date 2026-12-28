//! Explicit enrollment for the authenticated account. Client metadata is used
//! only as a label; it never selects a user, path, public key or key options.
#[cfg(target_os = "linux")]
use linux as account;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(windows)]
use windows as account;
#[cfg(windows)]
mod windows;

use p256::elliptic_curve::sec1::ToEncodedPoint;
use serde_json::{Value, json};
use ssh_key::public::{EcdsaPublicKey, KeyData};
use ssh_key::{HashAlg, PublicKey};
use std::fs::File;
use std::io::{self, BufRead, BufReader, ErrorKind, Read, Write};

pub(crate) const MAX_PUBLIC_LINE: usize = 8192;
const MAX_FILE: u64 = 8 * 1024 * 1024;

fn invalid_key() -> io::Error {
    crate::invalid("expected one OpenSSH public key (Ed25519, NIST P-256 or RSA >= 2048 bits)")
}

fn unsafe_path() -> io::Error {
    io::Error::new(
        ErrorKind::PermissionDenied,
        "unsafe SSH directory or authorized_keys ownership, permissions or links",
    )
}

fn parse(input: &str) -> io::Result<PublicKey> {
    if input.len() > MAX_PUBLIC_LINE {
        return Err(invalid_key());
    }
    let line = input
        .strip_suffix("\r\n")
        .or_else(|| input.strip_suffix('\n'))
        .unwrap_or(input);
    if line
        .chars()
        .any(|c| (c.is_control() && c != '\t') || matches!(c, '\u{2028}' | '\u{2029}'))
    {
        return Err(invalid_key());
    }
    // Do not send, log or persist the submitted comment, even on parse failure.
    let mut fields = line.split_ascii_whitespace();
    let algorithm = fields.next().ok_or_else(invalid_key)?;
    if !matches!(algorithm, "ssh-ed25519" | "ecdsa-sha2-nistp256" | "ssh-rsa") {
        return Err(invalid_key());
    }
    let blob = fields.next().ok_or_else(invalid_key)?;
    let key = PublicKey::from_openssh(&format!("{algorithm} {blob}")).map_err(|_| invalid_key())?;
    match key.key_data() {
        KeyData::Ed25519(ed) => {
            let point =
                ed25519_dalek::VerifyingKey::from_bytes(&ed.0).map_err(|_| invalid_key())?;
            if point.is_weak() {
                return Err(invalid_key());
            }
        }
        KeyData::Ecdsa(EcdsaPublicKey::NistP256(encoded)) => {
            // Compare compressed and uncompressed representations as one key.
            let point =
                p256::PublicKey::from_sec1_bytes(encoded.as_bytes()).map_err(|_| invalid_key())?;
            return Ok(PublicKey::new(
                KeyData::Ecdsa(EcdsaPublicKey::NistP256(point.to_encoded_point(false))),
                "",
            ));
        }
        KeyData::Rsa(rsa) => {
            let n = rsa.n.as_positive_bytes().ok_or_else(invalid_key)?;
            let e = rsa.e.as_positive_bytes().ok_or_else(invalid_key)?;
            if !(256..=2048).contains(&n.len())
                || (n.len() == 256 && n[0] < 0x80)
                || n[n.len() - 1] & 1 == 0
                || !(1..=8).contains(&e.len())
                || e == [1]
                || e[e.len() - 1] & 1 == 0
            {
                return Err(invalid_key());
            }
        }
        _ => return Err(invalid_key()),
    }
    Ok(key)
}

pub(crate) fn public_line(input: &str) -> io::Result<String> {
    parse(input)?.to_openssh().map_err(|_| invalid_key())
}

pub(crate) fn install(public_key: &str, client_name: &str) -> io::Result<Value> {
    if !reconsole_protocol::valid_name(client_name) {
        return Err(crate::invalid("invalid SSH client name"));
    }
    let key = parse(public_key)?;
    enroll(account::open()?, &key, client_name)
}

// Options are a single field, but quoted forced commands can contain spaces,
// escaped quotes and '#'. Comments need not be valid UTF-8.
fn field(line: &[u8]) -> (&[u8], &[u8]) {
    let line = line.trim_ascii_start();
    let mut quoted = false;
    let mut bytes = line.iter().enumerate().peekable();
    while let Some((i, &byte)) = bytes.next() {
        match byte {
            b'\\' if bytes.next_if(|(_, b)| **b == b'"').is_some() => (),
            b'"' => quoted = !quoted,
            b if !quoted && b.is_ascii_whitespace() => return line.split_at(i),
            _ => (),
        }
    }
    (line, &[])
}

fn contains_key(line: &[u8], name: &str, encoded: &str, key: &PublicKey) -> bool {
    let (first, rest) = field(line);
    if first.is_empty() || first.starts_with(b"#") {
        return false;
    }
    let (kind, rest) = if first == name.as_bytes() {
        (first, rest)
    } else {
        field(rest)
    };
    if kind != name.as_bytes() {
        return false;
    }
    let (blob, _) = field(rest);
    if blob == encoded.as_bytes() {
        return true;
    }
    // OpenSSH normally writes uncompressed P-256 points. Only a shorter
    // representation can encode that same point differently.
    if name != "ecdsa-sha2-nistp256" || blob.len() >= encoded.len() {
        return false;
    }
    let Ok(blob) = std::str::from_utf8(blob) else {
        return false;
    };
    parse(&format!("{name} {blob}")).is_ok_and(|existing| existing.key_data() == key.key_data())
}

fn enroll(mut file: File, key: &PublicKey, client_name: &str) -> io::Result<Value> {
    // Serialize the scan and append across manager instances. Do not rewrite
    // existing lines, change their ACLs, or grant a restricted key a second entry.
    let public = key.to_openssh().map_err(|_| invalid_key())?;
    let (name, encoded) = public.split_once(' ').ok_or_else(invalid_key)?;
    let too_large = || io::Error::new(ErrorKind::InvalidData, "authorized_keys too large");
    file.lock()?;
    let mut reader = BufReader::new((&file).take(MAX_FILE + 1));
    let mut line = Vec::new();
    let mut separator = "";
    let added = loop {
        line.clear();
        if reader.read_until(b'\n', &mut line)? == 0 {
            break true;
        }
        if reader.get_ref().limit() == 0 {
            return Err(too_large());
        }
        if contains_key(&line, name, encoded, key) {
            break false;
        }
        if !line.ends_with(b"\n") {
            separator = "\n";
        }
    };
    if added {
        let entry = format!("{separator}{public} reconsole:{client_name}\n");
        if reader.get_ref().limit() <= entry.len() as u64 {
            return Err(too_large());
        }
        file.write_all(entry.as_bytes())?;
        file.sync_all()?;
    }
    Ok(json!({"added": added, "fingerprint": key.fingerprint(HashAlg::Sha256).to_string()}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    const ED: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAILM+rvN+ot98qgEN796jTiQfZfG1KaT0PtFDJ/XFSqti";
    const EC: &str = "ecdsa-sha2-nistp256 AAAAE2VjZHNhLXNoYTItbmlzdHAyNTYAAAAIbmlzdHAyNTYAAABBBHwf2HMM5TRXvo2SQJjsNkiDD5KqiiNjrGVv3UUh+mMT5RHxiRtOnlqvjhQtBq0VpmpCV/PwUdhOig4vkbqAcEc=";

    pub(super) struct Temp(pub PathBuf);

    impl Temp {
        pub(super) fn new() -> Self {
            let id = getrandom::u64().unwrap();
            let path = std::env::temp_dir().join(format!("reconsole-key-{id:016x}"));
            #[cfg(target_os = "linux")]
            {
                use std::os::unix::fs::DirBuilderExt;
                fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
            }
            #[cfg(windows)]
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    #[test]
    fn accepts_only_single_public_lines_and_discards_comments() {
        for key in [ED, EC] {
            assert_eq!(public_line(&format!("{key} laptop user\r\n")).unwrap(), key);
        }
        for bad in [
            format!("no-pty {ED}"),
            format!("{ED}\n{EC}"),
            format!("{ED}\r{EC}"),
            format!("{ED}\n\n"),
            format!("{ED} \0hidden"),
            format!("{ED} {}", "x".repeat(MAX_PUBLIC_LINE)),
            ED.replace("ssh-ed25519", "ssh-rsa"),
            "-----BEGIN OPENSSH PRIVATE KEY-----".into(),
            "ssh-rsa AAAAB3NzaC1yc2EAAAADAQABAAAAAQM=".into(),
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"
                .into(),
        ] {
            assert!(public_line(&bad).is_err());
        }
    }

    #[test]
    fn preserves_restricted_entries_and_non_utf8_comments() {
        let temp = Temp::new();
        let path = temp.0.join("keys");
        let mut prior = format!("restrict,command=\"echo \\\"# hi\\\"\"\t{ED} old").into_bytes();
        prior.push(0xff);
        fs::write(&path, &prior).unwrap();
        let open = || File::options().read(true).append(true).open(&path).unwrap();
        let reply = enroll(open(), &parse(ED).unwrap(), "new").unwrap();
        assert_eq!(reply["added"], false);
        assert_eq!(
            reply["fingerprint"],
            "SHA256:UCUiLr7Pjs9wFFJMDByLgc3NrtdU344OgUM45wZPcIQ"
        );
        assert_eq!(fs::read(&path).unwrap(), prior);
        enroll(open(), &parse(EC).unwrap(), "new").unwrap();
        prior.extend_from_slice(format!("\n{EC} reconsole:new\n").as_bytes());
        assert_eq!(fs::read(&path).unwrap(), prior);
    }

    #[test]
    fn concurrent_enrollment_appends_once_and_ignores_commented_keys() {
        let temp = Temp::new();
        let path = temp.0.join("keys");
        fs::write(&path, format!("# {ED}\n")).unwrap();
        let submit = || {
            let file = File::options().read(true).append(true).open(&path).unwrap();
            enroll(file, &parse(ED).unwrap(), "laptop").unwrap()["added"] == true
        };
        std::thread::scope(|scope| {
            let other = scope.spawn(submit);
            assert_ne!(submit(), other.join().unwrap());
        });
        assert_eq!(
            fs::read_to_string(path).unwrap(),
            format!("# {ED}\n{ED} reconsole:laptop\n")
        );
    }
}
