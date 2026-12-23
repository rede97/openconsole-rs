use super::*;
use openconsole_rs_protocol::pipe;
use std::os::windows::fs::OpenOptionsExt;
use windows_sys::Win32::Storage::FileSystem::{
    FILE_FLAG_OVERLAPPED, FILE_GENERIC_READ, FILE_WRITE_DATA, SECURITY_IDENTIFICATION,
};
use windows_sys::Win32::System::Pipes::WaitNamedPipeW;

const TAIL: &str = "界\u{1f642}-TAIL";
// ReadOutputStringW projects multi-unit clusters to U+FFFD. The VT stream
// must still contain the full original cluster, including after reflow.
const API_TAIL: &str = "界\u{fffd}-TAIL";
const MOBILE: [&str; 6] = ["--size-policy", "fit", "--cols", "48", "--rows", "36"];

fn session() -> Session {
    Session {
        name: format!("grid-{:016x}", getrandom::u64().unwrap()),
        namespace: None,
        key: None,
    }
}

fn size(session: &Session) -> (u64, u64) {
    let info = session.info();
    (
        info["cols"].as_u64().unwrap(),
        info["rows"].as_u64().unwrap(),
    )
}

fn resize(session: &Session, cols: u64, rows: u64) {
    assert!(
        session
            .command("resize")
            .args([cols.to_string(), rows.to_string()])
            .status()
            .unwrap()
            .success()
    );
    assert_eq!(size(session), (cols, rows));
}

// The parent only sees VT. Inside the hosted application, verify the actual
// ConDrv buffer separately, including UTF-16 clusters and the cursor.
#[test]
#[ignore = "child of desktop_mobile_roundtrip"]
fn grid_client() {
    let name = std::env::var("RECONSOLE_TEST_NAME").unwrap();
    let ready = Event::new(&name, "ready");
    let advance = Event::new(&name, "advance");
    let output = unsafe { GetStdHandle(STD_OUTPUT_HANDLE) };
    let print = |s: &str| {
        let text: Vec<_> = s.encode_utf16().collect();
        let mut count = 0;
        assert_ne!(
            unsafe { WriteConsoleW(output, text.as_ptr(), text.len() as u32, &mut count, null()) },
            0
        );
        assert_eq!(count as usize, text.len());
    };
    let row = |y, width| {
        let mut text = [0u16; 160];
        let mut count = 0;
        assert_ne!(
            unsafe {
                ReadConsoleOutputCharacterW(
                    output,
                    text.as_mut_ptr(),
                    width,
                    COORD { X: 0, Y: y },
                    &mut count,
                )
            },
            0
        );
        String::from_utf16(&text[..count as usize])
            .unwrap()
            .trim_end()
            .to_owned()
    };
    let grid = |width, height| {
        let mut info = CONSOLE_SCREEN_BUFFER_INFO::default();
        assert_ne!(unsafe { GetConsoleScreenBufferInfo(output, &mut info) }, 0);
        assert_eq!((info.dwSize.X, info.dwSize.Y), (width, height));
        let w = info.srWindow;
        assert_eq!(
            (w.Left, w.Top, w.Right, w.Bottom),
            (0, 0, width - 1, height - 1)
        );
        let p = info.dwCursorPosition;
        assert!((0..width).contains(&p.X) && (0..height).contains(&p.Y));
        (p.X, p.Y)
    };
    let pause = || {
        ready.signal();
        advance.wait();
    };
    // A width-two glyph starts at column 48. A narrow grid must move it to
    // the second row without inserting a permanent space in the logical line.
    let prefix = "x".repeat(47);
    let line = format!("{prefix}{TAIL}");
    print(&format!("\x1b[H\x1b[2J{line}"));
    assert_eq!(grid(160, 48), (56, 0));
    pause();
    assert_eq!(grid(48, 36), (9, 1));
    assert_eq!(row(0, 48), prefix);
    assert_eq!(row(1, 48), API_TAIL);
    pause();
    assert_eq!(grid(160, 48), (56, 0));
    assert_eq!(row(0, 160), format!("{prefix}{API_TAIL}"));
    assert_eq!(row(1, 160), "");
    print("\x1b[?1049h\x1b[H\x1b[2JALT_PAGE\x1b[45;140H");
    pause();
    grid(48, 36);
    // Alternate screens are repainted by the TUI, not reflowed as a log.
    print("\x1b[H\x1b[2JALT_REDRAW");
    assert_eq!(row(0, 48), "ALT_REDRAW");
    print("\x1b[?1049l");
    grid(48, 36);
    assert_eq!(row(0, 48), prefix);
    assert_eq!(row(1, 48), API_TAIL);
    pause();
    grid(160, 48);
    assert_eq!(row(0, 160), format!("{prefix}{API_TAIL}"));
    print("\x1b[5;1HGRID_OK");
}

#[test]
fn desktop_mobile_roundtrip() {
    let session = session();
    let ready = Event::new(&session.name, "ready");
    let advance = Event::new(&session.name, "advance");
    let initial = success(
        session
            .command("start")
            .args(["--cols", "160", "--rows", "48", "--"])
            .arg(std::env::current_exe().unwrap())
            .args(["--ignored", "--exact", "resize::grid_client", "--nocapture"])
            .env("RECONSOLE_TEST_NAME", &session.name),
    );
    ready.wait();
    resize(&session, 48, 36);
    advance.signal();
    ready.wait();
    let mut view = View::with_options(&session, &["--size-policy", "preserve"]);
    view.expect(TAIL);
    assert_eq!(size(&session), (48, 36));
    resize(&session, 160, 48);
    advance.signal();
    view.expect("ALT_PAGE");
    ready.wait();
    view.detach(&session);
    assert_eq!(size(&session), (160, 48));
    let mut mobile = View::with_options(&session, &MOBILE);
    mobile.expect("\x1b[?1049h");
    let replay = String::from_utf8_lossy(&mobile.screen);
    let (main, _) = replay.split_once("\x1b[?1049h").unwrap();
    assert!(main.contains(&format!("\x1b[2;1H{TAIL}")), "{replay:?}");
    assert_eq!(size(&session), (48, 36));
    advance.signal();
    mobile.expect("ALT_REDRAW");
    mobile.expect("\x1b[?1049l");
    ready.wait();
    mobile.detach(&session);
    let mut desktop = View::with_options(&session, &["--cols", "160", "--rows", "48"]);
    desktop.expect(&format!("{}{TAIL}", "x".repeat(47)));
    assert_eq!(session.info()["pid"], initial["pid"]);
    advance.signal();
    desktop.expect("GRID_OK");
    desktop.exited();
}

#[test]
fn bounds_and_independent_sessions() {
    let (a, b) = (session(), session());
    for s in [&a, &b] {
        success(s.command("start").args(["--", "cmd.exe", "/d", "/q"]));
    }
    let mut peer = View::attach(&b);
    peer.expect(">");
    let other = b.info();
    resize(&a, 2, 2);
    resize(&a, 500, 300);
    for dims in [
        ["0", "12"],
        ["1", "2"],
        ["55", "1"],
        ["501", "12"],
        ["32", "301"],
        ["-1", "45"],
    ] {
        denied(a.command("resize").args(dims));
    }
    denied(
        a.command("attach")
            .args(["--size-policy", "preserve", "--cols", "50", "--rows", "20"]),
    );
    denied(a.command("attach").args(["--size-policy", "bogus"]));
    assert_eq!(size(&a), (500, 300));
    assert_session_unchanged(&b.info(), &other);
    peer.child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"set /a 12*34\r")
        .unwrap();
    peer.expect("408");
    peer.detach(&b);
}

#[test]
fn abandoned_attach_does_not_resize() {
    // Exercise the public ctl wire directly, deliberately omitting the vt connection.
    let session = session();
    let initial = success(session.command("start").args(["--", "cmd.exe", "/d", "/q"]));
    let scope = pipe::Namespace::current(pipe::DEFAULT_NAMESPACE).unwrap();
    let path = format!(r"\\.\pipe\{}{}.ctl", scope.prefix(), session.name);
    let ctl = std::fs::OpenOptions::new()
        .access_mode(FILE_GENERIC_READ | FILE_WRITE_DATA)
        .security_qos_flags(SECURITY_IDENTIFICATION)
        .custom_flags(FILE_FLAG_OVERLAPPED)
        .open(&path)
        .unwrap();
    assert_eq!(pipe::server_pid(&ctl).unwrap(), initial["pid"]);
    pipe::write_all(&ctl, b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"session.attach\",\"params\":{\"cols\":48,\"rows\":36}}\n", 1500).unwrap();
    let mut buf = [0; 4096];
    let n = pipe::read(&ctl, &mut buf, 1500).unwrap();
    let reply: serde_json::Value = serde_json::from_slice(&buf[..n]).unwrap();
    assert_session_unchanged(&reply["result"], &initial);
    drop(ctl);
    let wide: Vec<_> = path.encode_utf16().chain([0]).collect();
    assert_ne!(unsafe { WaitNamedPipeW(wide.as_ptr(), 1500) }, 0);
    assert_session_unchanged(&session.info(), &initial);
    denied(session.command("attach").stdin(Stdio::null()));
    denied(session.command("resize").args(["48", "36"]));
    assert!(session.command("detach").status().unwrap().success());
    assert_session_unchanged(&session.info(), &initial);
    let mut peer = View::attach(&session);
    peer.child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"set /a 12*34\r")
        .unwrap();
    peer.expect("408");
    peer.detach(&session);
}
