use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;
use std::io::{self, ErrorKind, Read, Write};

fn denied() -> io::Error {
    io::Error::new(
        ErrorKind::PermissionDenied,
        "terminal host authentication failed",
    )
}

fn nonce(bytes: &mut [u8]) -> io::Result<()> {
    getrandom::fill(bytes).map_err(|e| io::Error::other(e.to_string()))
}

fn transcript(
    path: &[u8],
    host_pid: u32,
    client_pid: u32,
    key: &[u8; 32],
    client: &[u8],
    server: &[u8],
) -> Hmac<Sha256> {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("32-byte HMAC key");
    mac.update(b"ReConsole/v1\0");
    mac.update(path);
    mac.update(&host_pid.to_le_bytes());
    mac.update(&client_pid.to_le_bytes());
    mac.update(client);
    mac.update(server);
    mac
}

/// Prove possession of the session key as a client and verify the host.
/// `path` is the canonical channel path without a trailing NUL. Use the
/// kernel-reported host PID and this process's client PID, never JSON values.
pub fn authenticate_client(
    io: &mut (impl Read + Write),
    path: &[u8],
    host_pid: u32,
    client_pid: u32,
    key: &[u8; 32],
) -> io::Result<()> {
    let mut hello = [0; 36];
    hello[..4].copy_from_slice(b"RC1\n");
    nonce(&mut hello[4..])?;
    io.write_all(&hello)?;
    io.flush()?;
    let mut reply = [0; 64];
    io.read_exact(&mut reply)?;
    let mut client = transcript(path, host_pid, client_pid, key, &hello[4..], &reply[..32]);
    let mut server = client.clone();
    server.update(b"server");
    server.verify_slice(&reply[32..]).map_err(|_| denied())?;
    client.update(b"client");
    io.write_all(&client.finalize().into_bytes())?;
    io.flush()?;
    let mut ack = [0];
    io.read_exact(&mut ack)?;
    if ack != [1] {
        return Err(denied());
    }
    Ok(())
}

/// Prove the host key and verify the connecting client's proof. Bind to the
/// canonical channel path and the OS-verified process pair as on the client.
/// Close the channel on error; never fall back to unauthenticated access.
pub fn authenticate_server(
    io: &mut (impl Read + Write),
    path: &[u8],
    host_pid: u32,
    client_pid: u32,
    key: &[u8; 32],
) -> io::Result<()> {
    let mut hello = [0; 36];
    io.read_exact(&mut hello)?;
    if &hello[..4] != b"RC1\n" {
        return Err(denied());
    }
    let mut reply = [0; 64];
    nonce(&mut reply[..32])?;
    let mut client = transcript(path, host_pid, client_pid, key, &hello[4..], &reply[..32]);
    let mut server = client.clone();
    server.update(b"server");
    reply[32..].copy_from_slice(&server.finalize().into_bytes());
    io.write_all(&reply)?;
    io.flush()?;
    let mut proof = [0; 32];
    io.read_exact(&mut proof)?;
    client.update(b"client");
    client.verify_slice(&proof).map_err(|_| denied())?;
    io.write_all(&[1])?;
    io.flush()
}
