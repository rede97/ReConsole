//! Authentication inside an already authenticated SSH channel. The signature
//! covers the original wire bytes, not a re-serialization of untrusted JSON.
use base64::{Engine, engine::general_purpose::STANDARD_NO_PAD};
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use sha2::{Digest, Sha256};
use std::io;

/// First frame of the paired-device handshake.
pub const HELLO: &[u8] = b"ReConsole/device/v1";
/// Optional bridge preflight, followed by a separate live manager challenge.
pub const WAKE: &[u8] = b"ReConsole/wake/v1";
/// Domain separation: '/' is forbidden in a service identifier.
pub fn wake_scope(service: &str) -> String {
    format!("wake/{service}")
}
/// Public key and signature preceding the original request bytes.
pub const HEADER: usize = 32 + 64;

fn transcript(service: &str, challenge: &[u8; 32], request: &[u8]) -> Vec<u8> {
    [HELLO, b"\0", service.as_bytes(), b"\0", challenge, request].concat()
}

/// Sign the exact bytes to be sent. Keep `seed` private; use the lowercase
/// service name or [`wake_scope`] for the separate launch challenge.
pub fn sign(seed: &[u8; 32], service: &str, challenge: &[u8; 32], request: &[u8]) -> Vec<u8> {
    let key = SigningKey::from_bytes(seed);
    let signature = key.sign(&transcript(service, challenge, request));
    [
        key.verifying_key().as_bytes().as_slice(),
        &signature.to_bytes(),
        request,
    ]
    .concat()
}

/// Verify the proof against this connection's fresh challenge and return
/// the public key and request. The caller must still authorize both.
pub fn verify<'a>(
    service: &str,
    challenge: &[u8; 32],
    packet: &'a [u8],
) -> io::Result<([u8; 32], &'a [u8])> {
    let denied = || io::Error::new(io::ErrorKind::PermissionDenied, "invalid device signature");
    let (header, request) = packet.split_at_checked(HEADER).ok_or_else(denied)?;
    let public = header[..32].try_into().unwrap();
    let signature = Signature::from_bytes(header[32..].try_into().unwrap());
    let key = VerifyingKey::from_bytes(&public).map_err(|_| denied())?;
    key.verify_strict(&transcript(service, challenge, request), &signature)
        .map_err(|_| denied())?;
    Ok((public, request))
}

/// Stable device identifier: SHA-256 of the raw 32-byte Ed25519 public key,
/// encoded with standard Base64 without padding. This is not an SSH key blob.
pub fn fingerprint(public: &[u8; 32]) -> String {
    let mut value = String::with_capacity("SHA256:".len() + 43);
    value.push_str("SHA256:");
    STANDARD_NO_PAD.encode_string(Sha256::digest(public), &mut value);
    value
}

/// The desktop user enters the value displayed on the enrolling device.
/// This is a public comparison string, never a substitute for the signature.
pub fn confirmation(packet: &[u8]) -> String {
    let digest = Sha256::digest(packet);
    format!(
        "{:08}",
        u64::from_be_bytes(digest[..8].try_into().unwrap()) % 100_000_000
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprint_uses_raw_key_and_unpadded_standard_base64() {
        let public = std::array::from_fn(|i| i as u8);
        assert_eq!(
            fingerprint(&public),
            "SHA256:Yw3NKWbEM2aRElRIu7JbT/QSpJxzLbLIq8G4WBvXEN0"
        );
    }

    #[test]
    fn signed_request_cannot_change_service_nonce_or_operation() {
        let mut packet = sign(&[7; 32], "desktop", &[1; 32], b"list");
        assert_eq!(verify("desktop", &[1; 32], &packet).unwrap().1, b"list");
        assert!(verify("other", &[1; 32], &packet).is_err());
        assert!(verify(&wake_scope("desktop"), &[1; 32], &packet).is_err());
        assert!(verify("desktop", &[2; 32], &packet).is_err());
        assert!(verify("desktop", &[1; 32], &packet[..HEADER - 1]).is_err());
        packet[HEADER..].copy_from_slice(b"kill");
        assert!(verify("desktop", &[1; 32], &packet).is_err());
    }
}
