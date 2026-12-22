//! Process-wide Windows console runtime. No pipe, authentication, UI or storage policy.
//!
//! Use [`run_headless`] for an inherited ConPTY or [`run_persistent`] for a
//! dedicated host process. ConDrv owns the process lifetime after startup.
//! Do not embed multiple consoles in one process or return from `main`.

mod events;
mod snapshot;

pub use events::{History, Output, Style, StyleRun};
pub use snapshot::Screen;
use std::convert::Infallible;
use std::ffi::c_void;
use std::io;
use std::process;
use std::sync::atomic::{AtomicBool, Ordering};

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
    fn rc_size(cols: *mut i32, rows: *mut i32) -> i32;
    fn rc_resize(cols: i32, rows: i32) -> i32;
    fn rc_attach(cols: i32, rows: i32) -> i32;
    fn rc_snapshot_timeout();
    fn rc_input(data: *const u8, len: usize) -> i32;
    fn rc_detach();
    fn rc_terminate();
}

/// The process's single native console. Its methods take the console lock;
/// never call them inside an output or history callback.
pub struct Console {
    attached: AtomicBool,
}

static CONSOLE: Console = Console {
    attached: AtomicBool::new(false),
};

fn check(hr: i32) -> io::Result<()> {
    if hr < 0 {
        Err(io::Error::from_raw_os_error(hr))
    } else {
        Ok(())
    }
}

fn start(first: i32, callbacks: Option<events::Callbacks>) -> i32 {
    let persistent = callbacks.is_some();
    let history = callbacks.as_ref().is_some_and(|c| c.history.is_some());
    events::install(callbacks);
    // The process command line and the callbacks live until process exit.
    // Persistent hosts must not inherit the launching terminal's streams.
    unsafe {
        let handle = |n: i32| {
            if persistent {
                std::ptr::null_mut()
            } else {
                GetStdHandle(n as u32)
            }
        };
        let hr =
            start_headless_console(GetCommandLineW(), handle(-10), handle(-11), first, history);
        if hr < 0 {
            process::exit(hr);
        }
        SetProcessShutdownParameters(0, 0);
        hr
    }
}

/// Run the ordinary `--headless` command line. Call once from `main`.
pub fn run_headless() -> ! {
    let hr = start(1, None);
    // Returning from main would kill the ConDrv worker and its clients.
    unsafe { ExitThread(hr as u32) }
}

/// Start a standalone host. `first_console_arg` is the argv index of the
/// first native option or `--` after the host's private arguments (at least 2).
/// Call once from `main`. The owner loop must not return. Client startup can
/// still be in progress when `serve` begins; console methods can report E_PENDING.
pub fn run_persistent(
    first_console_arg: i32,
    output: &'static dyn Output,
    history: Option<&'static dyn History>,
    serve: impl FnOnce(&'static Console) -> Infallible,
) -> ! {
    assert!(
        first_console_arg > 1,
        "a persistent host needs a private argv prefix"
    );
    start(
        first_console_arg,
        Some(events::Callbacks { output, history }),
    );
    match serve(&CONSOLE) {}
}

impl Console {
    /// Current grid dimensions, in character cells.
    pub fn size(&self) -> io::Result<(i32, i32)> {
        let (mut cols, mut rows) = (0, 0);
        check(unsafe { rc_size(&mut cols, &mut rows) })?;
        Ok((cols, rows))
    }

    /// Capture the active screen without attaching or keeping the console locked.
    pub fn snapshot(&self) -> io::Result<Screen> {
        snapshot::capture()
    }

    /// Resize the virtual character grid, also while detached.
    pub fn resize(&self, cols: i32, rows: i32) -> io::Result<()> {
        validate(cols, rows)?;
        check(unsafe { rc_resize(cols, rows) })
    }

    /// Acquire the only input seat. The initial resize and snapshot request
    /// are committed under one lock. Drop the returned guard to detach.
    pub fn attach(&self, size: Option<(i32, i32)>) -> io::Result<Attachment<'_>> {
        if let Some((cols, rows)) = size {
            validate(cols, rows)?;
        }
        if self.attached.swap(true, Ordering::AcqRel) {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "console already attached",
            ));
        }
        let guard = Attachment(self);
        let (cols, rows) = size.unwrap_or_default();
        check(unsafe { rc_attach(cols, rows) })?;
        Ok(guard)
    }

    /// Request shutdown of this console and its clients.
    pub fn terminate(&self) {
        unsafe { rc_terminate() }
    }
}

fn validate(cols: i32, rows: i32) -> io::Result<()> {
    if (2..=500).contains(&cols) && (2..=300).contains(&rows) {
        Ok(())
    } else {
        Err(io::ErrorKind::InvalidInput.into())
    }
}

/// Exclusive interactive attachment. The application continues after drop.
#[must_use]
pub struct Attachment<'a>(&'a Console);
impl Attachment<'_> {
    /// Feed UTF-8 VT input. Partial sequences are buffered until the next call.
    pub fn input(&self, bytes: &[u8]) -> io::Result<()> {
        check(unsafe { rc_input(bytes.as_ptr(), bytes.len()) })
    }

    /// Request a preview when the application has left an update incomplete.
    pub fn snapshot_timeout(&self) {
        unsafe { rc_snapshot_timeout() }
    }
}
impl Drop for Attachment<'_> {
    fn drop(&mut self) {
        unsafe { rc_detach() };
        self.0.attached.store(false, Ordering::Release);
    }
}
