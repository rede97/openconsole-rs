mod history;
mod session;

use openconsole_rs_protocol::{Secret, credential, generate_key, handoff, pipe};
use std::ffi::OsStr;
use std::io;
use std::process;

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

/// Run the headless or persistent host using the process command line.
pub fn run() -> ! {
    // Reserve the exclusive control pipe before any program can be launched.
    let Some(s) = persistent().unwrap_or_else(|e| process::exit(e.raw_os_error().unwrap_or(1)))
    else {
        openconsole_rs_core::run_headless();
    };
    history::init(s.history_bytes);
    let recorder =
        history::enabled().then_some(&history::Recorder as &dyn openconsole_rs_core::History);
    openconsole_rs_core::run_persistent(s.first_console_arg, &session::Sink, recorder, |console| {
        if let Some(file) = s.credential {
            file.persist()
                .unwrap_or_else(|e| process::exit(e.raw_os_error().unwrap_or(1)));
        }
        let endpoint = s
            .scope
            .session(&s.name, s.key.as_ref())
            .expect("validated before startup");
        session::serve(console, endpoint, s.listener);
    })
}
