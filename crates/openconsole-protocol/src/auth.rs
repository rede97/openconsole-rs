//! Optional prelude, before either JSON-RPC or any VT bytes. No fallback.
use crate::{
    Secret,
    pipe::{read, write_all},
};
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;
use std::fs::File;
use std::io;
use std::time::{Duration, Instant};

const TIMEOUT: Duration = Duration::from_millis(1500);
const HELLO: &[u8; 4] = b"RC1\n";

pub(crate) fn random(bytes: &mut [u8]) -> io::Result<()> {
    getrandom::fill(bytes).map_err(|_| io::Error::other("OS randomness unavailable"))
}

fn denied() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "session authentication failed",
    )
}

struct Exchange<'a> {
    file: &'a File,
    end: Instant,
}

impl Exchange<'_> {
    fn remaining(&self) -> io::Result<u32> {
        let ms = self
            .end
            .saturating_duration_since(Instant::now())
            .as_millis();
        if ms == 0 {
            return Err(io::ErrorKind::TimedOut.into());
        }
        Ok(ms as u32)
    }

    fn send(&self, bytes: &[u8]) -> io::Result<()> {
        write_all(self.file, bytes, self.remaining()?)
    }

    fn receive<const N: usize>(&self) -> io::Result<[u8; N]> {
        let mut bytes = [0; N];
        let mut offset = 0;
        while offset < N {
            let n = read(self.file, &mut bytes[offset..], self.remaining()?)?;
            if n == 0 {
                return Err(denied());
            }
            offset += n;
        }
        Ok(bytes)
    }
}

// Both PIDs come from the kernel. The canonical pipe name includes the
// owner, logon, namespace, session name and channel. Roles prevent reflection.
fn transcript(
    key: &Secret,
    name: &[u8],
    server: u32,
    client: u32,
    c: &[u8; 32],
    s: &[u8; 32],
) -> Hmac<Sha256> {
    let mut mac = Hmac::<Sha256>::new_from_slice(&key[..]).expect("HMAC accepts any key size");
    mac.update(b"ReConsole/v1\0");
    mac.update(name);
    mac.update(&server.to_le_bytes());
    mac.update(&client.to_le_bytes());
    mac.update(c);
    mac.update(s);
    mac
}

pub(crate) fn client(file: &File, key: &Secret, name: &[u8], pid: u32) -> io::Result<()> {
    let io = Exchange {
        file,
        end: Instant::now() + TIMEOUT,
    };
    let mut c = [0; 32];
    random(&mut c)?;
    io.send(HELLO)?;
    io.send(&c)?;
    let s = io.receive()?;
    let mut mac = transcript(key, name, pid, std::process::id(), &c, &s);
    let mut proof = mac.clone();
    proof.update(b"server");
    proof
        .verify_slice(&io.receive::<32>()?)
        .map_err(|_| denied())?;
    mac.update(b"client");
    io.send(&mac.finalize().into_bytes())?;
    if io.receive::<1>()? != [1] {
        return Err(denied());
    }
    Ok(())
}

pub(crate) fn server(file: &File, key: &Secret, name: &[u8], pid: u32) -> io::Result<()> {
    let io = Exchange {
        file,
        end: Instant::now() + TIMEOUT,
    };
    if io.receive::<4>()? != *HELLO {
        return Err(denied());
    }
    let c = io.receive()?;
    let mut s = [0; 32];
    random(&mut s)?;
    let mut mac = transcript(key, name, std::process::id(), pid, &c, &s);
    let mut proof = mac.clone();
    proof.update(b"server");
    io.send(&s)?;
    io.send(&proof.finalize().into_bytes())?;
    mac.update(b"client");
    mac.verify_slice(&io.receive::<32>()?)
        .map_err(|_| denied())?;
    io.send(&[1])
}
