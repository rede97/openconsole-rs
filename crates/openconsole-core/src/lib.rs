//! Process-wide Windows console runtime. No pipe, authentication, UI or storage policy.
//!
//! Use [`run_headless`] for an inherited ConPTY, [`run_persistent`] for a
//! dedicated host, or [`run_local`] for an in-process display. ConDrv owns
//! the process lifetime after startup.
//! Do not embed multiple consoles in one process or return from `main`.

mod events;
mod snapshot;

pub use events::{Display, Frame, History, Output, Style, StyleRun};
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
    fn start_console(
        command: *const u16,
        input: Handle,
        output: Handle,
        first_console_arg: i32,
        history_enabled: bool,
        local: bool,
    ) -> i32;
    fn rc_status(status: *mut Status) -> i32;
    fn rc_title(
        out: *mut c_void,
        copy: unsafe extern "C" fn(*mut c_void, *const u16, usize),
    ) -> i32;
    fn rc_resize(cols: i32, rows: i32) -> i32;
    fn rc_attach(cols: i32, rows: i32) -> i32;
    fn rc_snapshot_timeout();
    fn rc_input(data: *const u8, len: usize) -> i32;
    fn rc_detach();
    fn rc_terminate();
}

/// Last VT activity hint, using the same discriminants as framed VT events.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Activity {
    Idle,
    Progress,
    Error,
    Indeterminate,
    Paused,
    Succeeded,
    Failed,
    Finished,
}

/// Shell-reported command phase, independent of the taskbar progress hint.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandState {
    Unknown,
    Running,
    Succeeded,
    Failed,
    Finished,
}

/// One read of the native console state, without attachment or screen capture.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Status {
    /// Cumulative UTF-8 length of VT output processed since host startup.
    pub vt_bytes: u64,
    /// Approximate bytes in the last second, sampled in 50 ms buckets.
    pub vt_bytes_per_second: u64,
    age_ms: u64,
    pub cols: i32,
    pub rows: i32,
    code: u32,
    pub activity: Activity,
    progress: u8,
    pub command: CommandState,
}

const _: () = assert!(size_of::<Status>() == 40);

impl Status {
    /// Time since the last nonempty VT write, or None before the first write.
    pub fn last_output_ms_ago(&self) -> Option<u64> {
        (self.vt_bytes != 0).then_some(self.age_ms)
    }

    /// Display percentage; indeterminate and command notifications have no value.
    pub fn percent(&self) -> Option<u8> {
        matches!(
            self.activity,
            Activity::Progress | Activity::Error | Activity::Paused
        )
        .then_some(self.progress)
    }

    /// OSC 133;D result. The upstream parser maps malformed codes to UINT_MAX.
    pub fn exit_code(&self) -> Option<u32> {
        (matches!(self.command, CommandState::Succeeded | CommandState::Failed)
            && self.code != u32::MAX)
            .then_some(self.code)
    }
}

/// The process's single native console. Its methods take the console lock;
/// never call them inside an output, history or display callback.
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

fn start(first: i32, callbacks: events::Callbacks) -> i32 {
    let inherited = matches!(callbacks, events::Callbacks::Headless);
    let local = matches!(callbacks, events::Callbacks::Local(_));
    let history = matches!(callbacks, events::Callbacks::Persistent(_, Some(_)));
    events::install(callbacks);
    // The process command line and the callbacks live until process exit.
    // Standalone hosts must not inherit the launching terminal's streams.
    unsafe {
        let handle = |n: i32| {
            if inherited {
                GetStdHandle(n as u32)
            } else {
                std::ptr::null_mut()
            }
        };
        let hr = start_console(
            GetCommandLineW(),
            handle(-10),
            handle(-11),
            first,
            history,
            local,
        );
        if hr < 0 {
            process::exit(hr);
        }
        SetProcessShutdownParameters(0, 0);
        hr
    }
}

/// Run the ordinary `--headless` command line. Call once from `main`.
pub fn run_headless() -> ! {
    let hr = start(1, events::Callbacks::Headless);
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
        events::Callbacks::Persistent(output, history),
    );
    match serve(&CONSOLE) {}
}

/// Launch the native command line (default: cmd.exe) with an in-process display.
/// Call once from `main`. `run` owns the calling thread and must not return.
/// Display callbacks can begin before `run`; console methods can report
/// E_PENDING until the first client has initialized the console.
pub fn run_local(
    display: &'static dyn Display,
    run: impl FnOnce(&'static Console) -> Infallible,
) -> ! {
    start(1, events::Callbacks::Local(display));
    match run(&CONSOLE) {}
}

impl Console {
    /// Current grid dimensions, in character cells.
    pub fn size(&self) -> io::Result<(i32, i32)> {
        let state = self.status()?;
        Ok((state.cols, state.rows))
    }

    /// Read application hints and output counters under one lock. No output
    /// does not mean the program is idle, and hints are not process status.
    pub fn status(&self) -> io::Result<Status> {
        let mut state = std::mem::MaybeUninit::uninit();
        // SAFETY: on success rc_status initializes all fields, using only the
        // activity and command discriminants declared above.
        check(unsafe { rc_status(state.as_mut_ptr()) })?;
        Ok(unsafe { state.assume_init() })
    }

    /// The hosted console's current title, even when detached. The application
    /// controls this text; it is not a process identity or a trusted path.
    pub fn title(&self) -> io::Result<String> {
        unsafe extern "C" fn copy(out: *mut c_void, title: *const u16, len: usize) {
            // SAFETY: rc_title lends a nonempty UTF-16 view under the console
            // lock, only for this synchronous call with our exclusive output.
            let text = unsafe { std::slice::from_raw_parts(title, len) };
            unsafe { *out.cast::<String>() = String::from_utf16_lossy(text) };
        }

        let mut title = String::new();
        check(unsafe { rc_title(std::ptr::from_mut(&mut title).cast(), copy) })?;
        Ok(title)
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

    /// Feed UTF-8 VT input to the display's console, without attaching.
    /// Partial sequences are buffered. Only available with [`run_local`].
    pub fn local_input(&self, bytes: &[u8]) -> io::Result<()> {
        if !events::is_local() {
            return Err(io::ErrorKind::Unsupported.into());
        }
        check(unsafe { rc_input(bytes.as_ptr(), bytes.len()) })
    }

    /// Acquire a persistent host's only input seat. The initial resize and snapshot request
    /// are committed under one lock. Drop the returned guard to detach.
    pub fn attach(&self, size: Option<(i32, i32)>) -> io::Result<Attachment<'_>> {
        if events::is_local() {
            return Err(io::ErrorKind::Unsupported.into());
        }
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
