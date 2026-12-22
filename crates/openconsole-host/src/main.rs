#![windows_subsystem = "windows"]

use openconsole_protocol::{Secret, credential, generate_key, handoff, pipe};
mod history;
mod session;
mod snapshot;
use std::ffi::{OsStr, c_void};
use std::io;
use std::process;

type Handle = *mut c_void;

unsafe extern "system" {
    fn GetCommandLineW() -> *const u16;
    fn GetStdHandle(which: u32) -> Handle;
    fn SetProcessShutdownParameters(level: u32, flags: u32) -> i32;
    fn ExitThread(code: u32) -> !;
}

unsafe extern "C" {
    fn start_headless_console(
        command: *const u16,
        input: Handle,
        output: Handle,
        first_console_arg: i32,
        history_enabled: bool,
    ) -> i32;
}

struct Persistent {
    scope: pipe::Namespace,
    name: String,
    key: Option<Secret>,
    credential: Option<credential::PendingFile>,
    listener: pipe::Listener,
    first_console_arg: i32,
    history_bytes: usize,
}

fn persistent() -> io::Result<Option<Persistent>> {
    let mut args = std::env::args_os().skip(1).peekable();
    if args.next().as_deref() != Some(OsStr::new("--persistent")) {
        return Ok(None);
    }
    let invalid = || io::Error::from_raw_os_error(87);
    let name = args
        .next()
        .and_then(|s| s.into_string().ok())
        .ok_or_else(invalid)?;
    let mut first_console_arg = 3;
    let mut namespace = None;
    let mut history = None;
    let mut auth = None;
    let mut key_path = None;
    let mut handle = None;
    while let Some(arg) = args.peek() {
        if matches!(
            arg.to_str(),
            Some("--" | "--headless" | "--width" | "--height")
        ) {
            break;
        }
        let option = args.next().unwrap();
        let value = args
            .next()
            .filter(|s| !s.is_empty() && !s.as_encoded_bytes().starts_with(b"--"))
            .ok_or_else(invalid)?;
        let text = || value.to_str().ok_or_else(invalid);
        match option.to_str() {
            Some("--namespace") if namespace.is_none() => {
                namespace = Some(value.into_string().map_err(|_| invalid())?)
            }
            Some("--history") if history.is_none() => history = Some(pipe::history_bytes(text()?)?),
            Some("--auth") if auth.is_none() => auth = Some(value),
            Some("--key-file") if key_path.is_none() => {
                key_path = Some(std::path::PathBuf::from(value))
            }
            Some("--auth-handle") if handle.is_none() => {
                handle = Some(text()?.parse().map_err(|_| invalid())?)
            }
            _ => return Err(invalid()),
        }
        first_console_arg += 2;
    }
    // Do not let an unknown or misplaced option become the client command
    // through the upstream parser's implicit command-line fallback.
    if args.next_if(|s| s == "--headless").is_some() {
        first_console_arg += 1;
    }
    loop {
        match args.next().as_deref().and_then(OsStr::to_str) {
            Some("--") if args.next().is_some_and(|v| !v.is_empty()) => break,
            Some("--width" | "--height" | "--textMeasurement" | "--feature") => {
                args.next()
                    .filter(|s| !s.as_encoded_bytes().starts_with(b"--"))
                    .ok_or_else(invalid)?;
            }
            Some("--ambiguousIsWide") => {}
            _ => return Err(invalid()),
        }
    }
    let scope = pipe::Namespace::current(namespace.as_deref().unwrap_or(pipe::DEFAULT_NAMESPACE))?;
    let key = match (auth.as_deref(), key_path.as_deref(), handle) {
        (None, None, Some(handle)) => {
            // SAFETY: consume the launcher's private pipe before ConDrv starts.
            Some(unsafe { handoff::receive(handle)? })
        }
        (mode, Some(_), None) if mode.is_none_or(|s| s == "key") => Some(generate_key()?),
        (mode, None, None) if mode.is_none_or(|s| s == "user") => None,
        _ => return Err(invalid()),
    };
    let listener = pipe::Listener::new(scope.session(&name, key.as_ref())?, "ctl")?;
    let credential = key_path
        .map(|path| credential::save(&path, key.as_ref().unwrap(), scope.prefix().as_bytes()))
        .transpose()?;
    Ok(Some(Persistent {
        scope,
        name,
        key,
        credential,
        listener,
        first_console_arg,
        history_bytes: history.unwrap_or_default(),
    }))
}

fn main() {
    const STD_INPUT_HANDLE: u32 = -10_i32 as u32;
    const STD_OUTPUT_HANDLE: u32 = -11_i32 as u32;

    // Reserve the endpoint before creating any client process. A duplicate
    // name must fail without running the requested command even briefly.
    let server = persistent().unwrap_or_else(|e| process::exit(e.raw_os_error().unwrap_or(1)));
    let history_bytes = server.as_ref().map_or(0, |s| s.history_bytes);
    if history_bytes != 0 {
        history::init(history_bytes);
    }

    // SAFETY: the command line lives for the process lifetime. A persistent
    // host has no upstream terminal or signal channel to inherit.
    unsafe {
        let std_handle = |which| {
            if server.is_some() {
                std::ptr::null_mut()
            } else {
                GetStdHandle(which)
            }
        };
        let hr = start_headless_console(
            GetCommandLineW(),
            std_handle(STD_INPUT_HANDLE),
            std_handle(STD_OUTPUT_HANDLE),
            server.as_ref().map_or(1, |s| s.first_console_arg),
            history_bytes != 0,
        );
        if hr < 0 {
            process::exit(hr);
        }
        // Returning from main would kill the ConDrv worker and all its clients.
        SetProcessShutdownParameters(0, 0);
        if let Some(s) = server {
            if let Some(file) = s.credential {
                file.persist()
                    .unwrap_or_else(|e| process::exit(e.raw_os_error().unwrap_or(1)));
            }
            let endpoint = s
                .scope
                .session(&s.name, s.key.as_ref())
                .expect("validated before startup");
            session::serve(endpoint, s.listener);
        }
        ExitThread(hr as u32);
    }
}
