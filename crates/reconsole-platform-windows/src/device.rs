//! User-DPAPI device credentials for the optional service protocol.
use crate::credential::{self, Secret, generate_key};
use std::io;
use std::path::Path;

/// Separate DPAPI context from OpenConsole's per-session capabilities. The
/// client never receives a host key, including during first-time enrollment.
pub struct Identity {
    seed: Secret,
    pending: Option<credential::PendingFile>,
}

impl Identity {
    /// Open an existing device key, or exclusively create a pending one when
    /// `enroll` is true. Dropping it before [`Self::persist`] rolls creation back.
    pub fn open(path: &Path, service: &str, enroll: bool) -> io::Result<Self> {
        let context = format!("ReConsole/device/v1/{service}");
        let (seed, pending) = if enroll {
            let seed = generate_key()?;
            let file = credential::save(path, &seed, context.as_bytes())?;
            (seed, Some(file))
        } else {
            (credential::load(path, context.as_bytes(), false)?, None)
        };
        Ok(Self { seed, pending })
    }

    /// Sign the original request bytes for a fresh service or wake challenge.
    pub fn sign(&self, service: &str, challenge: &[u8; 32], request: &[u8]) -> Vec<u8> {
        reconsole_protocol::device::sign(&self.seed, service, challenge, request)
    }

    /// Commit a pending key after the pairing request has been accepted.
    pub fn persist(self) -> io::Result<()> {
        if let Some(file) = self.pending {
            file.persist()?;
        }
        Ok(())
    }
}
