use std::sync::OnceLock;

/// Output from an attached console. Called on native threads, possibly under
/// the console lock. Queue borrowed data before returning. Never perform I/O,
/// re-enter the console, or panic here. Returning false aborts this stream.
pub trait Output: Sync {
    fn enqueue(&self, bytes: &[u8], snapshot: bool) -> bool;
    fn activity(&self, kind: u8, percent: u8, initial: bool) -> bool;
    fn boundary(&self);
    fn abort(&self);
    /// Final bounded drain during process teardown; must not call the console.
    fn drain(&self);
}

/// Optional scrollback recorder. The same lock, lifetime and non-reentrancy
/// requirements as [`Output`] apply. A frame commits preceding lines/resizes.
pub trait History: Sync {
    fn checkpoint(&self) -> bool;
    fn gap(&self);
    fn resize(&self, cols: i32, rows: i32);
    fn line(&self, text: &str, wrapped: bool, runs: &[StyleRun]);
    fn frame(&self, data: &str, cols: i32, rows: i32, snapshot: bool);
}

/// Start of a style within a scrollback row, measured in UTF-8 bytes.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct StyleRun {
    pub offset: u32,
    pub style: Style,
}

/// Console cell attributes. Negative colors denote the default color.
#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Style {
    pub flags: u32,
    pub fg: i32,
    pub bg: i32,
    pub underline: i32,
}
const _: () = assert!(size_of::<StyleRun>() == 20);

pub(super) struct Callbacks {
    pub output: &'static dyn Output,
    pub history: Option<&'static dyn History>,
}
static CALLBACKS: OnceLock<Option<Callbacks>> = OnceLock::new();

pub(super) fn install(callbacks: Option<Callbacks>) {
    assert!(
        CALLBACKS.set(callbacks).is_ok(),
        "only one console per process"
    );
}

fn callbacks() -> &'static Callbacks {
    CALLBACKS
        .get()
        .and_then(Option::as_ref)
        .expect("persistent mode")
}

fn history() -> &'static dyn History {
    callbacks().history.expect("history enabled")
}

// Native calls lend these buffers only until the event returns. An empty
// vector may have a null data pointer. No pointer is exposed to consumers.
unsafe fn borrowed<'a, T>(data: *const T, len: usize) -> &'a [T] {
    if len == 0 {
        &[]
    } else {
        unsafe { std::slice::from_raw_parts(data, len) }
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rc_enqueue(data: *const u8, len: usize, snapshot: bool) -> bool {
    callbacks()
        .output
        .enqueue(unsafe { borrowed(data, len) }, snapshot)
}
#[unsafe(no_mangle)]
extern "C" fn rc_activity(kind: u8, percent: u8, initial: bool) -> bool {
    callbacks().output.activity(kind, percent, initial)
}
#[unsafe(no_mangle)]
extern "C" fn rc_history_boundary() {
    callbacks().output.boundary()
}
#[unsafe(no_mangle)]
extern "C" fn rc_abort_stream() {
    callbacks().output.abort()
}
#[unsafe(no_mangle)]
extern "C" fn rc_drain() {
    callbacks().output.drain()
}
#[unsafe(no_mangle)]
extern "C" fn rc_history_checkpoint() -> bool {
    history().checkpoint()
}
#[unsafe(no_mangle)]
extern "C" fn rc_history_gap() {
    history().gap()
}
#[unsafe(no_mangle)]
extern "C" fn rc_history_resize(cols: i32, rows: i32) {
    history().resize(cols, rows)
}
#[unsafe(no_mangle)]
unsafe extern "C" fn rc_history_line(
    data: *const u8,
    len: usize,
    wrapped: bool,
    runs: *const StyleRun,
    count: usize,
) {
    // The native row serializer converts complete UTF-16 runs to UTF-8.
    let text = unsafe { std::str::from_utf8_unchecked(borrowed(data, len)) };
    history().line(text, wrapped, unsafe { borrowed(runs, count) });
}
#[unsafe(no_mangle)]
unsafe extern "C" fn rc_history_frame(
    data: *const u8,
    len: usize,
    cols: i32,
    rows: i32,
    snapshot: bool,
) {
    let text = unsafe { std::str::from_utf8_unchecked(borrowed(data, len)) };
    history().frame(text, cols, rows, snapshot);
}
