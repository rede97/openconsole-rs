use crate::{Secret, client, credential, pipe};
use serde_json::{Value, json};
use std::fs::File;
use std::io;
use std::path::Path;
use std::time::Instant;

/// A local session verified at connection time. Opening a client does not
/// claim its interactive seat. Each subsequent RPC checks the original PID.
pub struct Client {
    scope: pipe::Namespace,
    name: String,
    key: Option<Secret>,
    pid: u32,
}

impl Client {
    /// Connect to a user-authenticated session in the default namespace.
    pub fn connect(name: &str) -> io::Result<Self> {
        Self::connect_in(pipe::DEFAULT_NAMESPACE, name, None)
    }

    /// Connect to a named session, optionally using its existing DPAPI file.
    pub fn connect_in(namespace: &str, name: &str, key_file: Option<&Path>) -> io::Result<Self> {
        let scope = pipe::Namespace::current(namespace)?;
        let key = key_file
            .map(|p| credential::load(p, scope.prefix().as_bytes()))
            .transpose()?;
        let info = client::control(
            scope.session(name, key.as_ref())?,
            "session.info",
            json!({}),
        )?;
        let pid = info["pid"].as_u64().expect("verified host PID") as u32;
        Ok(Self {
            scope,
            name: name.to_owned(),
            key,
            pid,
        })
    }

    /// PID obtained from the verified named pipe, not just from JSON.
    pub fn pid(&self) -> u32 {
        self.pid
    }

    fn session(&self) -> pipe::Session<'_> {
        self.scope
            .session(&self.name, self.key.as_ref())
            .expect("validated session")
    }

    fn request(&self, method: &str, params: Value) -> io::Result<Value> {
        client::request(
            self.session(),
            method,
            params,
            Some(self.pid),
            Instant::now() + client::TIMEOUT,
        )
    }

    /// Retrieve dimensions, attachment status and history without attaching.
    /// New hosts also include `telemetry` with activity, command and VT output
    /// counters. A missing field means unsupported, not an idle application.
    pub fn info(&self) -> io::Result<Value> {
        self.request("session.info", json!({}))
    }

    /// Read the active page, including its cursor, without claiming the seat.
    pub fn snapshot(&self) -> io::Result<Value> {
        let mut data = Vec::new();
        client::export(
            &mut data,
            self.session(),
            "session.snapshot",
            "snap",
            json!({"format":"json"}),
            Some(self.pid),
        )?;
        Ok(serde_json::from_slice(&data)?)
    }

    /// Acquire a raw VT stream without changing the grid. Only one client
    /// may be attached at a time. The host sends a snapshot before live VT.
    pub fn attach(&self) -> io::Result<VtStream> {
        self.request("session.attach", json!({}))?;
        pipe::open_overlapped(self.session(), "vt", Some(self.pid)).map(VtStream)
    }

    /// Change the application's grid, in columns and rows, even while detached.
    pub fn resize(&self, cols: u16, rows: u16) -> io::Result<()> {
        self.request("session.resize", json!({"cols":cols,"rows":rows}))
            .map(drop)
    }

    /// Disconnect the current viewer, including a different process's viewer.
    pub fn detach(&self) -> io::Result<()> {
        self.request("session.detach", json!({})).map(drop)
    }

    /// End this console session and its applications.
    pub fn terminate(&self) -> io::Result<()> {
        self.request("session.terminate", json!({})).map(drop)
    }
}

/// Raw VT input/output. Drop to release the connection. One reader and one
/// writer may run concurrently; a read need not end at a UTF-8 boundary.
pub struct VtStream(File);

impl VtStream {
    /// Read output, waiting at most `timeout_ms` milliseconds.
    pub fn read(&self, bytes: &mut [u8], timeout_ms: u32) -> io::Result<usize> {
        pipe::read(&self.0, bytes, timeout_ms)
    }

    /// Send terminal input, waiting at most `timeout_ms` milliseconds.
    pub fn write_all(&self, bytes: &[u8], timeout_ms: u32) -> io::Result<()> {
        pipe::write_all(&self.0, bytes, timeout_ms)
    }
}
