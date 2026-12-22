use super::*;
use openconsole_protocol::pipe;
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

#[test]
#[ignore = "real application for paged_scrollback_tracks_the_real_snapshot"]
fn producer() {
    let name = std::env::var("RECONSOLE_TEST_NAME").unwrap();
    let ready = Event::new(&name, "ready");
    let advance = Event::new(&name, "advance");
    let output = unsafe { GetStdHandle(STD_OUTPUT_HANDLE) };
    for s in [
        concat!(
            "\x1b[H\x1b[2J\x1b[48;2;0;0;0m   \x1b[0m\r\n",
            "a\x1b[8mSECRET\x1b[0mb\r\n",
            "\x1b[1;3;4:3;38;2;1;2;3;48;5;25;58:5:196mthree\x1b[0m\r\n",
            "界\x1b[91;7;9mX\x1b[0m.\x1b[44m  \x1b[0m\r\n",
            "five\r\nsix\r\nseven\r\neight\r\nnine"
        ),
        "\r\nten\r\neleven",
        "\x1b[?1049h\x1b[Halternate\r\nalt\r\nalt\r\nalt\r\nalt\r\nDONE",
    ] {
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
fn paged_scrollback_tracks_the_real_snapshot() {
    let s = Session {
        name: format!("paged-{:016x}", getrandom::u64().unwrap()),
        namespace: None,
        key: None,
    };
    let ready = Event::new(&s.name, "ready");
    let advance = Event::new(&s.name, "advance");
    let host = success(
        s.command("start")
            .args(["--cols", "40", "--rows", "4", "--history", "256KiB", "--"])
            .arg(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "--ignored",
                "scrollback::producer",
                "--nocapture",
            ])
            .env("RECONSOLE_TEST_NAME", &s.name),
    );
    ready.wait();
    let ns = pipe::Namespace::current(pipe::DEFAULT_NAMESPACE).unwrap();
    let peer = Peer {
        path: format!(r"\\.\pipe\{}{}", ns.prefix(), s.name),
        pid: host["pid"].as_u64().unwrap() as u32,
    };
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
    advance.signal();
}
