use super::*;
use openconsole_rs_protocol::pipe;
use serde_json::{Value, json};
use std::fs::{File, OpenOptions};
use std::os::windows::fs::OpenOptionsExt;
use windows_sys::Win32::Storage::FileSystem::{
    FILE_FLAG_OVERLAPPED, FILE_GENERIC_READ, FILE_WRITE_DATA, SECURITY_IDENTIFICATION,
};
use windows_sys::Win32::System::Pipes::WaitNamedPipeW;

// This test executable isn't adjacent to the host. Use the public wire and
// pin the kernel PID to the instance returned by the authenticated launcher.
struct Peer {
    path: String,
    pid: u32,
}
impl Peer {
    fn open(&self, channel: &str) -> File {
        let path = format!("{}.{channel}", self.path);
        let wide: Vec<_> = path.encode_utf16().chain([0]).collect();
        assert_ne!(
            unsafe { WaitNamedPipeW(wide.as_ptr(), 3000) },
            0,
            "{channel}"
        );
        let file = OpenOptions::new()
            .access_mode(FILE_GENERIC_READ | FILE_WRITE_DATA)
            .security_qos_flags(SECURITY_IDENTIFICATION)
            .custom_flags(FILE_FLAG_OVERLAPPED)
            .open(path)
            .unwrap();
        assert_eq!(pipe::server_pid(&file).unwrap(), self.pid);
        file
    }

    fn request(&self, method: &str, params: Value) -> Value {
        let ctl = self.open("ctl");
        let body = json!({"id":1,"jsonrpc":"2.0","method":method,"params":params});
        pipe::write_all(&ctl, format!("{body}\n").as_bytes(), 3000).unwrap();
        let mut buf = [0; 4096];
        let n = pipe::read(&ctl, &mut buf, 3000).unwrap();
        serde_json::from_slice(&buf[..n]).unwrap()
    }

    fn page(&self, id: &str, generation: u64, before: u64) -> Value {
        let reply=self.request("session.history",json!({"format":"lines","session_id":id,"generation":generation,"before":before,"rows":3}));
        assert!(reply.get("result").is_some(), "{reply}");
        let stream = self.open("hist");
        let mut body = Vec::new();
        loop {
            let n = u32::from_le_bytes(read(&stream)) as usize;
            if n == 0 {
                break;
            }
            assert!(n <= pipe::HISTORY_CHUNK && body.len() + n < 4096);
            let start = body.len();
            body.resize(start + n, 0);
            fill(&stream, &mut body[start..]);
        }
        let json: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["session_id"], id);
        json
    }
}

fn fill(file: &File, mut buf: &mut [u8]) {
    while !buf.is_empty() {
        let n = pipe::read(file, buf, 3000).unwrap();
        assert_ne!(n, 0);
        buf = &mut buf[n..];
    }
}
fn read<const N: usize>(file: &File) -> [u8; N] {
    let mut buf = [0; N];
    fill(file, &mut buf);
    buf
}

fn until_mark(file: &File, needle: &str) -> (String, [u64; 4]) {
    let mut output = Vec::new();
    for _ in 0..100 {
        let n = u32::from_le_bytes(read(file)) as usize;
        if n == 0 {
            let mark = std::array::from_fn(|_| u64::from_le_bytes(read(file)));
            if output.windows(needle.len()).any(|s| s == needle.as_bytes()) {
                return (String::from_utf8(output).unwrap(), mark);
            }
        } else {
            assert!(n < 65536);
            let at = output.len();
            output.resize(at + n, 0);
            fill(file, &mut output[at..]);
        }
    }
    panic!("missing {needle}");
}

fn produce(frames: &[&str]) {
    let name = std::env::var("RECONSOLE_TEST_NAME").unwrap();
    let ready = Event::new(&name, "ready");
    let advance = Event::new(&name, "advance");
    let output = unsafe { GetStdHandle(STD_OUTPUT_HANDLE) };
    for s in frames {
        let text: Vec<_> = s.encode_utf16().collect();
        let mut n = 0;
        assert_ne!(
            unsafe { WriteConsoleW(output, text.as_ptr(), text.len() as u32, &mut n, null()) },
            0
        );
        assert_eq!(n as usize, text.len());
        ready.signal();
        advance.wait();
    }
}

#[test]
#[ignore = "real application for paged_scrollback_tracks_the_real_snapshot"]
fn producer() {
    produce(&[
        concat!(
            "\x1b[H\x1b[2J\x1b[48;2;0;0;0m   \x1b[0m\r\n",
            "a\x1b[8mSECRET\x1b[0mb\r\n",
            "\x1b[1;3;4:3;38;2;1;2;3;48;5;25;58:5:196mthree\x1b[0m\r\n",
            "界\x1b[91;7;9mX\x1b[0m.\x1b[44m  \x1b[0m\r\n",
            "five\r\nsix\r\nseven\r\neight\r\nnine"
        ),
        "\r\nten\r\neleven",
        "\x1b[?1049h\x1b[Halternate\r\nalt\r\nalt\r\nalt\r\nalt\r\n\x1b[3JDONE",
        "\x1b[?1049l\x1b[H\x1b[2JNEW",
        "\x1b[3J",
    ]);
}

fn launch(producer: &str, history: &str) -> (Session, Peer, Event, Event) {
    let s = Session {
        name: format!("paged-{:016x}", getrandom::u64().unwrap()),
        namespace: None,
        key: None,
    };
    let ready = Event::new(&s.name, "ready");
    let advance = Event::new(&s.name, "advance");
    let host = success(
        s.command("start")
            .args(["--cols", "40", "--rows", "4", "--history", history, "--"])
            .arg(std::env::current_exe().unwrap())
            .args(["--exact", "--ignored", producer, "--nocapture"])
            .env("RECONSOLE_TEST_NAME", &s.name),
    );
    ready.wait();
    let ns = pipe::Namespace::current(pipe::DEFAULT_NAMESPACE).unwrap();
    let peer = Peer {
        path: format!(r"\\.\pipe\{}{}", ns.prefix(), s.name),
        pid: host["pid"].as_u64().unwrap() as u32,
    };
    (s, peer, ready, advance)
}

#[test]
#[ignore = "real application for activity_survives_detach"]
fn activity_producer() {
    produce(&[
        "\x1b[H\x1b[2JBEFORE\x1b]9;4;1;37\x07",
        concat!(
            "\x1b]9;4;1;61\x07\x1b]9;4;1;61\x07",
            "\x1b]9;4;4\x07\x1b]9;4;2;0\x07\x1b]9;4;0\x07",
            "\x1b]9;4;2\x07\x1b]9;4;3\x07\x1b]133;D;0\x07"
        ),
        "\x1b]133;C\x07\x1b]133;D\x07",
        "\x1b]133;D;23\x1b\\",
        "\x1bc",
    ]);
}

const TELEMETRY_FRAMES: &[&str] = &[
    "\x1b]133;C\x07\x1b]9;4;1;37\x07",
    "界🙂\x1b]9;4;3\x07",
    "\x1b]9;4;4\x07",
    "\x1b]9;4;2;0\x07",
    "\x1b]133;D;23\x1b\\",
    "\x1b]133;C\x07",
    "\x1b]133;D;0\x07",
    "\x1b]133;D\x07",
    "\x1bc",
];

#[test]
#[ignore = "real ConDrv writer for status_without_a_viewer"]
fn telemetry_producer() {
    produce(TELEMETRY_FRAMES);
}

#[test]
fn status_without_a_viewer() {
    let (session, peer, ready, advance) = launch("scrollback::telemetry_producer", "0");
    let info = || peer.request("session.info", json!({}))["result"].take();
    let first = info();
    assert_eq!(first["attached"], false);
    assert_eq!(first["history"]["stored_bytes"], 0);
    assert_eq!(
        first["telemetry"]["activity"],
        json!({"kind":"progress","percent":37})
    );
    assert_eq!(
        first["telemetry"]["command"],
        json!({"state":"running","exit_code":null})
    );
    let mut total = first["telemetry"]["vt"]["bytes_total"].as_u64().unwrap();
    assert!(total >= TELEMETRY_FRAMES[0].len() as u64);
    // The producer is blocked on our event. A status read must not itself
    // count as output, nor clear a running command when the rate decays.
    std::thread::sleep(Duration::from_millis(1100));
    let quiet = session.info();
    assert_eq!(quiet["telemetry"]["vt"]["bytes_total"], total);
    assert_eq!(quiet["telemetry"]["vt"]["bytes_per_second"], 0);
    assert!(
        quiet["telemetry"]["vt"]["last_output_ms_ago"]
            .as_u64()
            .unwrap()
            >= 1000
    );
    assert_eq!(quiet["telemetry"]["command"]["state"], "running");
    assert_eq!(quiet["attached"], false);

    let phases = [
        ("busy", None, "running", None),
        ("paused", Some(37), "running", None),
        ("error", Some(37), "running", None),
        ("failure", None, "failure", Some(23)),
        ("idle", None, "running", None),
        ("success", None, "success", Some(0)),
        ("finished", None, "finished", None),
        ("idle", None, "unknown", None),
    ];
    for (i, (activity, percent, command, code)) in phases.into_iter().enumerate() {
        advance.signal();
        ready.wait();
        total += TELEMETRY_FRAMES[i + 1].len() as u64;
        let sample = info();
        assert_eq!(sample["attached"], false);
        assert_eq!(sample["pid"], peer.pid);
        let t = &sample["telemetry"];
        assert_eq!(t["activity"], json!({"kind":activity,"percent":percent}));
        assert_eq!(t["command"], json!({"state":command,"exit_code":code}));
        assert_eq!(t["vt"]["bytes_total"], total);
        if i == 0 {
            assert_eq!(t["vt"]["bytes_per_second"], TELEMETRY_FRAMES[1].len());
        }
    }
    advance.signal();
}

#[track_caller]
fn next_activity(stream: &File, scrollback: bool) -> [u8; 4] {
    for _ in 0..100 {
        match u32::from_le_bytes(read(stream)) {
            u32::MAX => return read(stream),
            0 => {
                assert!(scrollback, "unsolicited history boundary");
                read::<32>(stream);
            }
            n => {
                assert!(n < 65536);
                fill(stream, &mut vec![0; n as usize]);
            }
        }
    }
    panic!("missing activity");
}

#[test]
fn activity_survives_detach() {
    for history in ["0", "256KiB"] {
        let (_session, peer, ready, advance) = launch("scrollback::activity_producer", history);
        let step = || {
            advance.signal();
            ready.wait();
        };
        let attach = |params, scrollback| {
            let reply = peer.request("session.attach", params);
            assert_eq!(reply["result"]["activity"], 1, "{reply}");
            assert_eq!(reply["result"].get("scrollback").is_some(), scrollback);
            let stream = peer.open("vt");
            let n = u32::from_le_bytes(read(&stream));
            assert!((1..65536).contains(&n));
            let mut snapshot = vec![0; n as usize];
            fill(&stream, &mut snapshot);
            assert!(String::from_utf8(snapshot).unwrap().contains("BEFORE"));
            stream
        };
        let detach = |stream| {
            assert_eq!(peer.request("session.detach", json!({}))["result"], true);
            drop(stream);
        };

        let scrollback = history != "0";
        let stream = attach(json!({"activity":1, "scrollback":1}), scrollback);
        assert_eq!(next_activity(&stream, scrollback), [1, 37, 1, 0]);
        let info = peer.request("session.info", json!({}));
        assert_eq!(info["result"]["attached"], true);
        assert_eq!(info["result"]["telemetry"]["activity"]["percent"], 37);
        let total = info["result"]["telemetry"]["vt"]["bytes_total"]
            .as_u64()
            .unwrap();
        if scrollback {
            assert_eq!(u32::from_le_bytes(read(&stream)), 0);
            read::<32>(&stream);
        }
        step();
        for (kind, value) in [(1, 61), (4, 61), (2, 61), (0, 0), (2, 100), (3, 0), (5, 0)] {
            assert_eq!(next_activity(&stream, scrollback), [kind, value, 0, 0]);
        }
        detach(stream);

        let info = peer.request("session.info", json!({}));
        assert_eq!(info["result"]["telemetry"]["command"]["exit_code"], 0);
        let after = info["result"]["telemetry"]["vt"]["bytes_total"]
            .as_u64()
            .unwrap();
        assert!(after > total);
        // No scrollback request, even on a history-enabled host.
        let stream = attach(json!({"activity":1}), false);
        assert_eq!(next_activity(&stream, false), [5, 0, 1, 0]);
        let info = peer.request("session.info", json!({}));
        assert_eq!(info["result"]["telemetry"]["vt"]["bytes_total"], after);
        step();
        assert_eq!(next_activity(&stream, false), [0, 0, 0, 0]);
        assert_eq!(next_activity(&stream, false), [7, 0, 0, 0]);
        detach(stream);

        step(); // The failed command completed while nobody was attached.
        let stream = attach(json!({"activity":1}), false);
        assert_eq!(next_activity(&stream, false), [6, 0, 1, 0]);
        step(); // RIS
        assert_eq!(next_activity(&stream, false), [0, 0, 0, 0]);
        if !scrollback {
            let info = peer.request("session.info", json!({}));
            assert_eq!(info["result"]["history"]["budget_bytes"], 0);
            assert_eq!(info["result"]["history"]["segments"], 0);
            assert_eq!(info["result"]["history"]["stored_bytes"], 0);
        }
        advance.signal();
    }
}

#[test]
fn paged_scrollback_tracks_the_real_snapshot() {
    let (_session, peer, ready, advance) = launch("scrollback::producer", "256KiB");
    let reply = peer.request("session.attach", json!({"scrollback":1}));
    let id = reply["result"]["scrollback"]["session_id"]
        .as_str()
        .unwrap();
    let stream = peer.open("vt");
    let (screen, [seq, generation, _, end]) = until_mark(&stream, "nine");
    assert!(screen.contains("six") && !screen.contains("five"));
    let bad=peer.request("session.history",json!({"format":"lines","session_id":"previous","generation":generation,"before":end,"rows":3}));
    assert_eq!(bad["error"]["code"], -32005);
    let invalid = peer.request(
        "session.history",
        json!({"format":"lines","session_id":id,"generation":generation,"before":end,"rows":129}),
    );
    assert_eq!(invalid["error"]["code"], -32602);
    advance.signal();
    ready.wait();
    let (_, new) = until_mark(&stream, "eleven");
    assert!(new[0] > seq);
    assert_eq!(new[3], end + 2);
    // Request the original cutoff after more output: the seam must not move.
    let page = peer.page(id, generation, end);
    assert_eq!(page["lines"][0]["text"], "three");
    assert_eq!(
        page["lines"][0]["runs"],
        json!([[0, 0x305, 0x01010203, 25, 196]])
    );
    assert_eq!(page["lines"][1]["text"], "界X.  ");
    assert_eq!(
        page["lines"][1]["runs"],
        json!([[3, 0x50, 9, -1, -1], [4, 0, -1, -1, -1], [5, 0, -1, 4, -1]])
    );
    assert!(page["lines"][2].get("runs").is_none());
    let older = peer.page(id, generation, end - 3);
    let lines = older["lines"].as_array().unwrap();
    let blank = &lines[lines.len() - 2];
    assert_eq!(blank["text"], "   ");
    assert_eq!(blank["runs"], json!([[0, 0, -1, 0x01000000, -1]]));
    let masked = lines.last().unwrap();
    assert_eq!(masked["text"], "a      b");
    assert_eq!(
        masked["runs"],
        json!([[1, 32, -1, -1, -1], [7, 0, -1, -1, -1]])
    );
    assert_eq!(page["lines"][2]["line_id"], end - 1);
    assert_eq!(page["lines"][2]["text"], "five");
    advance.signal();
    ready.wait();
    let (_, alt) = until_mark(&stream, "DONE");
    assert_eq!(alt[3], new[3]);
    let page = peer.page(id, generation, new[3]);
    assert_eq!(page["lines"][1]["text"], "six");
    assert_eq!(page["lines"][2]["text"], "seven");
    assert!(
        peer.page(id, generation + 1, new[3])["lines"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    // A completed request must not leave the next viewer racing a stale
    // history listener when navigating back and forth across the same seam.
    for _ in 0..16 {
        assert_eq!(peer.page(id, generation, end)["lines"][0]["text"], "three");
        assert_eq!(peer.page(id, generation, new[3])["lines"][1]["text"], "six");
    }
    advance.signal();
    ready.wait();
    let (_, erased) = until_mark(&stream, "NEW");
    assert!(erased[2] < erased[3], "ED 2 must preserve history");
    advance.signal();
    ready.wait();
    let (_, cleared) = until_mark(&stream, "\x1b[3J");
    assert_eq!(cleared[2], cleared[3]);
    assert_eq!(cleared[3], erased[3]);
    assert!(
        peer.page(id, generation, erased[3])["lines"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    advance.signal();
}
