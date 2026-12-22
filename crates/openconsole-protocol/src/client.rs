//! PID-bound control requests and data connections for local clients.
use crate::pipe;
use serde_json::{Value, json};
use std::fs::File;
use std::io::{self, ErrorKind, Write};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{ERROR_BROKEN_PIPE, ERROR_NO_DATA, ERROR_PIPE_NOT_CONNECTED};

/// Default budget for one control request or export chunk.
pub const TIMEOUT: Duration = Duration::from_secs(5);

fn remaining(deadline: Instant) -> io::Result<u32> {
    let ms = deadline
        .saturating_duration_since(Instant::now())
        .as_millis();
    if ms == 0 {
        return Err(io::Error::new(ErrorKind::TimedOut, "session timed out"));
    }
    Ok(ms as u32)
}

/// Send a single v1 request. Pass the PID from a verified earlier request
/// to avoid operating on a replacement host with a reused session name.
pub fn request(
    session: pipe::Session<'_>,
    method: &str,
    params: Value,
    expected_pid: Option<u32>,
    deadline: Instant,
) -> io::Result<Value> {
    remaining(deadline)?;
    let file = pipe::open_overlapped(session, "ctl", expected_pid)?;
    let pid = pipe::server_pid(&file)?;
    let mut message =
        serde_json::to_vec(&json!({"jsonrpc":"2.0", "method":method, "params":params, "id":1}))?;
    message.push(b'\n');
    let closed = |e: io::Error| {
        if matches!(
            e.raw_os_error().map(|v| v as u32),
            Some(ERROR_BROKEN_PIPE | ERROR_NO_DATA | ERROR_PIPE_NOT_CONNECTED)
        ) {
            io::Error::new(
                ErrorKind::PermissionDenied,
                "control connection closed; check session access and --key-file",
            )
        } else {
            e
        }
    };
    pipe::write_all(&file, &message, remaining(deadline)?).map_err(closed)?;

    let mut buf = [0; 4096];
    let mut used = 0;
    let malformed = || io::Error::new(ErrorKind::InvalidData, "invalid session response");
    while used < buf.len() {
        let count = pipe::read(&file, &mut buf[used..], remaining(deadline)?).map_err(closed)?;
        if count == 0 {
            return Err(io::Error::from(ErrorKind::UnexpectedEof));
        }
        let start = used;
        used += count;
        if buf[start..used].contains(&b'\n') {
            break;
        }
    }
    drop(file);
    if buf[used - 1] != b'\n' {
        return Err(malformed());
    }
    let mut response: Value = serde_json::from_slice(&buf[..used])?;
    if response["jsonrpc"] != "2.0" || response["id"] != 1 {
        return Err(malformed());
    }
    if let Some(error) = response.get("error") {
        let kind = if error["code"] == -32002 {
            ErrorKind::WouldBlock
        } else {
            ErrorKind::Other
        };
        return Err(io::Error::new(
            kind,
            error["message"].as_str().ok_or_else(malformed)?.to_owned(),
        ));
    }
    let result = response["result"].take();
    if matches!(
        method,
        "session.info" | "session.attach" | "session.history" | "session.snapshot"
    ) {
        if result["pid"] != pid
            || result["namespace"] != session.scope.name()
            || result["owner"] != session.scope.owner()
            || result["auth"] != session.auth_mode()
            || !result["name"]
                .as_str()
                .is_some_and(|n| n.eq_ignore_ascii_case(session.name))
        {
            return Err(malformed());
        }
    } else if result != true {
        return Err(malformed());
    }
    Ok(result)
}

/// Send a single request to the named session using the default timeout.
pub fn control(session: pipe::Session<'_>, method: &str, params: Value) -> io::Result<Value> {
    request(session, method, params, None, Instant::now() + TIMEOUT)
}

/// Reserve the interactive seat and open its VT stream on the same host.
pub fn attach(session: pipe::Session<'_>, params: Value) -> io::Result<(u32, File)> {
    let info = control(session, "session.attach", params)?;
    let pid = info["pid"].as_u64().expect("verified host PID") as u32;
    let vt = pipe::open_overlapped(session, "vt", Some(pid))?;
    Ok((pid, vt))
}

/// Stream the text or JSON export without occupying the interactive seat.
pub fn history(
    out: impl Write,
    session: pipe::Session<'_>,
    format: &str,
    limit: Option<usize>,
) -> io::Result<()> {
    if !matches!(format, "text" | "json") || limit == Some(0) {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "expected --format text|json and a positive --limit",
        ));
    }
    let mut params = json!({"format": format});
    if let Some(bytes) = limit {
        params["limit"] = json!(bytes);
    }
    export(out, session, "session.history", "hist", params, None)
}

/// Read the active screen once, without attaching or requiring history.
pub fn snapshot(out: impl Write, session: pipe::Session<'_>, format: &str) -> io::Result<()> {
    if !matches!(format, "text" | "json") {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "expected --format text|json",
        ));
    }
    export(
        out,
        session,
        "session.snapshot",
        "snap",
        json!({"format": format}),
        None,
    )
}

pub(crate) fn export(
    mut out: impl Write,
    session: pipe::Session<'_>,
    method: &str,
    channel: &str,
    params: Value,
    expected_pid: Option<u32>,
) -> io::Result<()> {
    let info = request(
        session,
        method,
        params,
        expected_pid,
        Instant::now() + TIMEOUT,
    )?;
    let pid = info["pid"].as_u64().expect("verified host PID") as u32;
    let file = pipe::open_overlapped(session, channel, Some(pid))?;
    let receive = |mut buf: &mut [u8]| -> io::Result<()> {
        let deadline = Instant::now() + TIMEOUT;
        while !buf.is_empty() {
            let n = pipe::read(&file, buf, remaining(deadline)?)?;
            if n == 0 {
                return Err(ErrorKind::UnexpectedEof.into());
            }
            buf = &mut buf[n..];
        }
        Ok(())
    };
    let mut remaining_bytes = if channel == "snap" {
        16 << 20
    } else {
        usize::MAX
    };
    let mut buf = [0; pipe::HISTORY_CHUNK + 3];
    let mut pending = 0;
    loop {
        let mut header = [0; 4];
        receive(&mut header)?;
        let n = u32::from_le_bytes(header) as usize;
        if n == 0 && pending == 0 {
            return out.flush();
        }
        if n == 0 || n > pipe::HISTORY_CHUNK || n > remaining_bytes {
            return Err(ErrorKind::InvalidData.into());
        }
        remaining_bytes -= n;
        receive(&mut buf[pending..pending + n])?;
        // Windows console stdout expects whole UTF-8 characters, whereas a
        // pipe chunk can end in the middle of a four-byte code point.
        let end = pending + n;
        let valid = match std::str::from_utf8(&buf[..end]) {
            Ok(_) => end,
            Err(e) if e.error_len().is_none() => e.valid_up_to(),
            Err(_) => return Err(ErrorKind::InvalidData.into()),
        };
        out.write_all(&buf[..valid])?;
        pending = end - valid;
        buf.copy_within(valid..end, 0);
    }
}
