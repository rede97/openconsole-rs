//! Run with `cargo run --release -p openconsole-rs-core --example capture -- --capture -- cmd.exe /d /q`.
//! The custom prefix occupies argv[1]. No pipe server or protocol library is used.
use openconsole_rs_core::{Output, run_persistent};
use std::sync::mpsc::{SyncSender, TrySendError, sync_channel};
use std::time::{Duration, Instant};

struct Changed(SyncSender<()>);

impl Output for Changed {
    fn enqueue(&self, _bytes: &[u8], _snapshot: bool) -> bool {
        // Coalesce notifications. Capture and rendering belong outside the lock.
        !matches!(self.0.try_send(()), Err(TrySendError::Disconnected(_)))
    }
    fn activity(&self, _: u8, _: u8, _: bool) -> bool {
        true
    }
    fn boundary(&self) {}
    fn abort(&self) {
        let _ = self.0.try_send(());
    }
    fn drain(&self) {
        let _ = self.0.try_send(());
    }
}

fn main() {
    assert_eq!(
        std::env::args_os().nth(1).as_deref(),
        Some(std::ffi::OsStr::new("--capture"))
    );
    let (tx, rx) = sync_channel(1);
    // One callback object for the entire process lifetime.
    static EVENTS: std::sync::OnceLock<Changed> = std::sync::OnceLock::new();
    let events = EVENTS.get_or_init(|| Changed(tx));
    run_persistent(2, events, None, |console| {
        let deadline = Instant::now() + Duration::from_secs(5);
        while console.size().is_err() {
            assert!(Instant::now() < deadline, "console startup timed out");
            std::thread::sleep(Duration::from_millis(10));
        }
        let seat = console.attach(Some((80, 25))).unwrap();
        seat.input(b"set /a 77*99\r").unwrap();
        loop {
            rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap();
            let screen = console.snapshot().unwrap();
            if screen.text().contains("7623") {
                println!("{:?}: {}", screen.size(), screen.text().trim_end());
                seat.input(b"exit\r").unwrap();
                loop {
                    std::thread::park();
                }
            }
        }
    })
}
