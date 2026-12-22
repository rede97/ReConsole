//! Authentication inside an already authenticated SSH channel. The signature
//! covers the original wire bytes, not a re-serialization of untrusted JSON.
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use sha2::{Digest, Sha256};
use std::io;

pub const HELLO: &[u8] = b"ReConsole/device/v1";
pub const HEADER: usize = 32 + 64;

fn transcript(service: &str, challenge: &[u8; 32], request: &[u8]) -> Vec<u8> {
    [HELLO, b"\0", service.as_bytes(), b"\0", challenge, request].concat()
}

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
    fn signed_request_cannot_change_service_nonce_or_operation() {
        let mut packet = sign(&[7; 32], "desktop", &[1; 32], b"list");
        assert_eq!(verify("desktop", &[1; 32], &packet).unwrap().1, b"list");
        assert!(verify("other", &[1; 32], &packet).is_err());
        assert!(verify("desktop", &[2; 32], &packet).is_err());
        assert!(verify("desktop", &[1; 32], &packet[..HEADER - 1]).is_err());
        packet[HEADER..].copy_from_slice(b"kill");
        assert!(verify("desktop", &[1; 32], &packet).is_err());
    }
}
