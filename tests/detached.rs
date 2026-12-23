//! One real ConDrv client in the background, with separate short-lived CLI processes.
use std::io::{Read, Write};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::process::{Child, Command, Stdio};
use std::ptr::{null, null_mut};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
use windows_sys::Win32::System::Console::*;
use windows_sys::Win32::System::Threading::{CreateEventW, SetEvent, WaitForSingleObject};

#[path = "detached/differential.rs"]
mod differential;
#[path = "detached/history.rs"]
mod history;
#[path = "detached/resize.rs"]
mod resize;
#[path = "detached/scrollback.rs"]
mod scrollback;
#[path = "detached/snapshot.rs"]
mod snapshot;

const LIMIT: Duration = Duration::from_secs(8);

// Cargo only builds CARGO_BIN_EXE_* targets from the package owning this
// integration test. Build the sibling CLI once, even on a clean checkout.
fn cli() -> Command {
    static BUILD: std::sync::Once = std::sync::Once::new();
    BUILD.call_once(|| {
        let mut cargo = Command::new(env!("CARGO"));
        cargo.args(["build", "--quiet", "-p", "openconsole-rs-cli"]);
        if !cfg!(debug_assertions) {
            cargo.arg("--release");
        }
        assert!(cargo.status().unwrap().success());
    });
    Command::new(
        std::path::Path::new(env!("CARGO_BIN_EXE_OpenConsole"))
            .with_file_name("openconsole-cli.exe"),
    )
}

struct Event(OwnedHandle);
impl Event {
    fn new(name: &str, suffix: &str) -> Self {
        let wide: Vec<_> = format!("Local\\reconsole-test-{name}-{suffix}\0")
            .encode_utf16()
            .collect();
        let h = unsafe { CreateEventW(null(), 0, 0, wide.as_ptr()) };
        assert!(!h.is_null());
        Self(unsafe { OwnedHandle::from_raw_handle(h) })
    }
    #[track_caller]
    fn wait(&self) {
        assert_eq!(
            unsafe { WaitForSingleObject(self.0.as_raw_handle(), LIMIT.as_millis() as u32) },
            WAIT_OBJECT_0
        );
    }
    fn signal(&self) {
        assert_ne!(unsafe { SetEvent(self.0.as_raw_handle()) }, 0);
    }
}

// Launched by start, never directly by a normal test run. No VT reader exists
// when this client issues its queries, and the parent never provides a reply.
#[test]
#[ignore = "child of reconnect_same_process"]
fn console_client() {
    let name = std::env::var("RECONSOLE_TEST_NAME").unwrap();
    let ready = Event::new(&name, "ready");
    let advance = Event::new(&name, "advance");
    let input = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
    let output = unsafe { GetStdHandle(STD_OUTPUT_HANDLE) };
    assert_ne!(
        unsafe { SetConsoleMode(input, ENABLE_VIRTUAL_TERMINAL_INPUT) },
        0
    );
    let write = |s: &str| {
        let wide: Vec<u16> = s.encode_utf16().collect();
        let mut n = 0;
        assert_ne!(
            unsafe { WriteConsoleW(output, wide.as_ptr(), wide.len() as u32, &mut n, null()) },
            0
        );
        assert_eq!(n as usize, wide.len());
    };
    let read = || {
        let mut buf = [0u16; 256];
        let mut n = 0;
        assert_ne!(
            unsafe {
                ReadConsoleW(
                    input,
                    buf.as_mut_ptr().cast(),
                    buf.len() as u32,
                    &mut n,
                    null_mut(),
                )
            },
            0
        );
        String::from_utf16(&buf[..n as usize]).unwrap()
    };
    write("\x1b[2J\x1b[3;6H\x1b[6n\x1b[18t\x1b[c\x1b]10;?\x07\x1b]11;?\x07");
    let mut replies = String::new();
    while !replies.contains("11;rgb:") {
        replies += &read();
    }
    for answer in ["\x1b[3;6R", "\x1b[8;25;80t", "\x1b[?61;", "10;rgb:"] {
        assert!(replies.contains(answer), "{replies:?}");
    }
    write(
        "\x1b[2J\x1b[HMAIN_STATE\x1b[?1049h\x1b[H\x1b[38;2;7;8;9m离线Ω\x1b[0m\x1b[?2004h\x1b[?25l",
    );
    ready.signal();
    assert_eq!(read(), "a");
    write("\x1b[2;1HLIVE_ONE");
    advance.wait();
    write("\x1b[2;1H\x1b[2KDETACHED_EDIT\x1b[4;7H\x1b[6n");
    assert_eq!(read(), "\x1b[4;7R");
    // Reattach between the start and end of an escape sequence. The client
    // must never see the bare suffix as printable text.
    write("\x1b[38;2;123;");
    ready.signal();
    assert_eq!(read(), "b");
    write("45;67mSPLIT_COMPLETE\x1b[0m");
    assert_eq!(read(), "c");
    write("\x1b[?1049l\x1b[?25hBACK_ON_MAIN");
    advance.wait();

    // Do not finish the frame until the new connection has sent input. This
    // forces an actual mid-frame attach without sleeps or scheduling guesses.
    write("\x1b[?2026h\x1b[H\x1b[2JINCOMPLETE_FRAME");
    ready.signal();
    assert_eq!(read(), "d");
    write("\x1b[H\x1b[2JCOMMITTED_FRAME\x1b[?2026l");
    for i in 0..64 {
        write(&format!("|{i:02}"));
    }
    write("BURST_END");
    advance.wait();

    // No more writes until the viewer sees the timeout snapshot.
    write("\x1b[?2026h\x1b[H\x1b[2JFRAME_WITHOUT_END");
    ready.signal();
    assert_eq!(read(), "e");
    write("\x1b[?2026lLIVE_AFTER_TIMEOUT");
    advance.wait();

    // SetConsoleMode resets the parser without another VT ProcessString.
    // The next legacy write must go live, not wait for a stale CSI.
    write("\x1b[H\x1b[2JRESET_TEST\x1b[38;");
    ready.signal();
    assert_eq!(read(), "f");
    assert_ne!(
        unsafe { SetConsoleMode(output, ENABLE_PROCESSED_OUTPUT | ENABLE_WRAP_AT_EOL_OUTPUT) },
        0
    );
    write("LEGACY_AFTER_RESET");
    assert_eq!(read(), "q");
    write("FINISHED_OK");
}

struct Session {
    name: String,
    namespace: Option<String>,
    key: Option<std::path::PathBuf>,
}
impl Session {
    fn command(&self, method: &str) -> Command {
        let mut cmd = cli();
        cmd.arg(method);
        if method != "list" {
            cmd.arg(&self.name);
        }
        if let Some(ns) = &self.namespace {
            cmd.args(["--namespace", ns]);
        }
        if let Some(path) = &self.key {
            cmd.arg("--key-file").arg(path);
        }
        cmd
    }
    fn info(&self) -> serde_json::Value {
        success(&mut self.command("info"))
    }
}
// Output counters and time since the last write can change even when the
// rejected operation leaves the session and its interactive seat untouched.
fn assert_session_unchanged(actual: &serde_json::Value, expected: &serde_json::Value) {
    for field in [
        "name",
        "namespace",
        "owner",
        "pid",
        "auth",
        "attached",
        "cols",
        "rows",
        "history",
    ] {
        assert_eq!(actual[field], expected[field], "{field}");
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.command("kill").output();
        if let Some(path) = &self.key {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn success(cmd: &mut Command) -> serde_json::Value {
    let output = cmd.output().unwrap();
    assert!(
        output.status.success(),
        "{cmd:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn denied(cmd: &mut Command) {
    let output = cmd.output().unwrap();
    assert!(
        !output.status.success() && output.stdout.is_empty(),
        "{cmd:?}: {output:?}"
    );
}

#[test]
fn scoped_capabilities() {
    let ns = format!("private-{:016x}", getrandom::u64().unwrap());
    let key = |suffix: &str| std::env::temp_dir().join(format!("{ns}-{suffix}.rckey"));
    let protected = Session {
        name: "work".into(),
        namespace: Some(ns.clone()),
        key: Some(key("one")),
    };
    let other = Session {
        name: "other".into(),
        namespace: Some(ns.clone()),
        key: Some(key("two")),
    };
    let public = Session {
        name: "work".into(),
        namespace: Some(format!("{ns}-local")),
        key: None,
    };
    let start = |s: &Session| success(s.command("start").args(["--", "cmd.exe", "/d", "/q"]));
    let initial = success(
        protected
            .command("start")
            .args(["--auth", "key", "--", "cmd.exe", "/d", "/q"]),
    );
    assert_eq!(initial["auth"], "key");
    assert_eq!(initial["namespace"], ns);
    assert!(initial["owner"].as_str().unwrap().starts_with("S-1-"));
    let separate = start(&public);
    assert_eq!(separate["auth"], "user");
    assert_ne!(separate["pid"], initial["pid"]);
    assert_eq!(separate["owner"], initial["owner"]);
    start(&other);
    assert_eq!(success(&mut public.command("list"))["pid"], separate["pid"]);
    assert_eq!(
        success(&mut protected.command("list"))["pid"],
        initial["pid"]
    );
    let hidden = cli().args(["list", "--namespace", &ns]).output().unwrap();
    assert!(hidden.status.success() && hidden.stdout.is_empty());
    let file = protected.key.as_ref().unwrap();
    let original = std::fs::read(file).unwrap();
    denied(protected.command("start").args(["--", "cmd.exe"]));
    assert_eq!(std::fs::read(file).unwrap(), original);
    let duplicate = key("duplicate");
    denied(
        cli()
            .args([
                "start",
                "WORK",
                "--namespace",
                &ns.to_ascii_uppercase(),
                "--key-file",
            ])
            .arg(&duplicate)
            .args(["--", "cmd.exe"]),
    );
    assert!(!duplicate.exists());
    for args in [
        &["info"][..],
        &["attach"],
        &["resize", "102", "45"],
        &["detach"],
        &["kill"],
    ] {
        let mut cmd = cli();
        cmd.args([args[0], "work", "--namespace", &ns])
            .args(&args[1..]);
        denied(&mut cmd);
        denied(cmd.arg("--key-file").arg(other.key.as_ref().unwrap()));
    }
    assert_session_unchanged(&protected.info(), &initial);
    let mixed_case = success(
        cli()
            .args([
                "info",
                "Work",
                "--namespace",
                &ns.to_ascii_uppercase(),
                "--key-file",
            ])
            .arg(file),
    );
    assert_eq!(mixed_case["pid"], initial["pid"]);
    denied(public.command("kill").arg("--key-file").arg(file));
    assert_session_unchanged(&public.info(), &separate);

    let mut v = View::attach(&protected);
    v.expect(">");
    v.child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"set /a 712*61\r")
        .unwrap();
    v.expect("43432");
    denied(cli().args(["detach", "work", "--namespace", &ns]));
    assert_eq!(protected.info()["attached"], true);
    v.detach(&protected);
    let mut restored = View::attach(&protected);
    restored.expect("43432");
    assert_eq!(protected.info()["pid"], initial["pid"]);
    assert!(
        protected
            .command("resize")
            .args(["93", "29"])
            .status()
            .unwrap()
            .success()
    );
    assert_eq!(protected.info()["cols"], 93);
    assert!(protected.command("kill").status().unwrap().success());
    restored.exited();
}

#[test]
fn invalid_options_and_failed_start_are_closed() {
    let name = format!("missing-{:016x}", getrandom::u64().unwrap());
    let path = std::env::temp_dir().join(format!("{name}.rckey"));
    for args in [
        ["--namespace", "bad.name"],
        ["--auth", "key"],
        ["--auth", "unknown"],
        ["--namespace", ".."],
    ] {
        denied(
            cli()
                .args(["start", &name])
                .args(args)
                .args(["--", "cmd.exe", "/d", "/c", "exit"]),
        );
    }
    denied(
        cli()
            .args(["start", &name, "--auth", "user", "--key-file"])
            .arg(&path)
            .args(["--", "cmd.exe"]),
    );
    denied(
        cli()
            .args(["start", &name, "--auth", "key", "--key-file"])
            .arg(&path)
            .args(["--", "missing-reconsole-command-24098.exe"]),
    );
    assert!(!path.exists());
    denied(cli().args(["info", &name]));
}

struct View {
    child: Child,
    rx: Receiver<Vec<u8>>,
    screen: Vec<u8>,
}
impl View {
    fn attach(session: &Session) -> Self {
        Self::with_options(session, &[])
    }
    fn with_options(session: &Session, options: &[&str]) -> Self {
        let mut child = session
            .command("attach")
            .args(options)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut out = child.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut buf = [0; 8192];
            while let Ok(n) = out.read(&mut buf) {
                if n == 0 || tx.send(buf[..n].to_vec()).is_err() {
                    break;
                }
            }
        });
        Self {
            child,
            rx,
            screen: Vec::new(),
        }
    }
    fn expect(&mut self, marker: &str) {
        let end = Instant::now() + LIMIT;
        while !self
            .screen
            .windows(marker.len())
            .any(|w| w == marker.as_bytes())
        {
            let data = self
                .rx
                .recv_timeout(end.saturating_duration_since(Instant::now()))
                .unwrap_or_else(|e| {
                    panic!(
                        "{marker:?}: {e}, received {:?}",
                        String::from_utf8_lossy(&self.screen)
                    )
                });
            self.screen.extend(data);
        }
    }
    fn send(&mut self, key: u8) {
        self.child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(&[key])
            .unwrap();
    }
    fn detach(mut self, session: &Session) {
        assert!(session.command("detach").status().unwrap().success());
        self.exited();
    }
    fn exited(&mut self) {
        let end = Instant::now() + LIMIT;
        while self.child.try_wait().unwrap().is_none() {
            assert!(Instant::now() < end, "attach failed to exit");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(self.child.wait().unwrap().success());
    }
}
impl Drop for View {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn standalone_shell_has_a_usable_terminal_type() {
    for (inherited, expected) in [
        (Some("dumb"), "xterm-256color"),
        (None, "xterm-256color"),
        (Some("vt100"), "vt100"),
    ] {
        let session = Session {
            name: format!("term-{:016x}", getrandom::u64().unwrap()),
            namespace: None,
            key: None,
        };
        let mut start = session.command("start");
        match inherited {
            Some(value) => start.env("TERM", value),
            None => start.env_remove("TERM"),
        };
        success(start.args(["--", "cmd.exe", "/d", "/q", "/k", "set", "TERM"]));
        let mut view = View::attach(&session);
        view.expect(&format!("TERM={expected}"));
        view.detach(&session);
    }
}

#[test]
fn reconnect_same_process() {
    let session = Session {
        name: format!("probe-{}", std::process::id()),
        namespace: None,
        key: None,
    };
    let ready = Event::new(&session.name, "ready");
    let advance = Event::new(&session.name, "advance");
    let start = session
        .command("start")
        .args(["--cols", "80", "--rows", "25", "--"])
        .arg(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", "console_client", "--nocapture"])
        .env("RECONSOLE_TEST_NAME", &session.name)
        .output()
        .unwrap();
    assert!(
        start.status.success(),
        "{}",
        String::from_utf8_lossy(&start.stderr)
    );
    ready.wait();
    let before = session.info();
    assert_eq!(before["attached"], false);
    assert!(
        !session
            .command("start")
            .args(["--", "cmd.exe", "/d", "/q"])
            .output()
            .unwrap()
            .status
            .success()
    );
    let mut view = View::attach(&session);
    for text in [
        "MAIN_STATE",
        "\x1b[?1049h",
        "38;2;7;8;9m离线Ω",
        "\x1b[?2004h",
    ] {
        view.expect(text);
    }
    assert!(!session.command("attach").output().unwrap().status.success());
    view.send(b'a');
    view.expect("LIVE_ONE");
    view.detach(&session);
    advance.signal();
    ready.wait();
    let mut next = View::attach(&session);
    next.expect("DETACHED_EDIT");
    assert!(!String::from_utf8_lossy(&next.screen).contains("LIVE_ONE"));
    assert_eq!(session.info()["pid"], before["pid"]);
    assert!(
        session
            .command("resize")
            .args(["103", "37"])
            .status()
            .unwrap()
            .success()
    );
    let info = session.info();
    assert_eq!(
        (info["cols"].as_u64(), info["rows"].as_u64()),
        (Some(103), Some(37))
    );
    next.send(b'b');
    next.expect("SPLIT_COMPLETE");
    let stream = String::from_utf8_lossy(&next.screen);
    assert!(
        stream.contains("38;2;123;45;67mSPLIT_COMPLETE"),
        "{stream:?}"
    );
    next.send(b'c');
    next.expect("BACK_ON_MAIN");
    next.detach(&session);

    advance.signal();
    ready.wait();
    let mut frame = View::attach(&session);
    frame.send(b'd');
    frame.expect("BURST_END");
    let output = String::from_utf8_lossy(&frame.screen);
    assert!(!output.contains("INCOMPLETE_FRAME"), "{output:?}");
    assert_eq!(output.matches("COMMITTED_FRAME").count(), 1);
    let burst: String = (0..64).map(|i| format!("|{i:02}")).collect();
    assert!(output.ends_with(&format!("{burst}BURST_END")), "{output:?}");
    assert_eq!(output.matches("\x1bc").count(), 1);
    frame.detach(&session);

    advance.signal();
    ready.wait();
    let mut stalled = View::attach(&session);
    stalled.expect("FRAME_WITHOUT_END");
    stalled.send(b'e');
    stalled.expect("LIVE_AFTER_TIMEOUT");
    assert_eq!(
        String::from_utf8_lossy(&stalled.screen)
            .matches("\x1bc")
            .count(),
        1
    );
    stalled.detach(&session);

    advance.signal();
    ready.wait();
    let mut reset = View::attach(&session);
    reset.expect("RESET_TEST");
    reset.send(b'f');
    reset.expect("LEGACY_AFTER_RESET");
    reset.send(b'q');
    reset.expect("FINISHED_OK");
    reset.exited();
}
