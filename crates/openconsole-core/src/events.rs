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
    /// Advance the scrollback cutoff on the next committed frame (ED 3).
    fn clear_scrollback(&self);
    fn checkpoint(&self) -> bool;
    fn gap(&self);
    fn resize(&self, cols: i32, rows: i32);
    fn line(&self, text: &str, wrapped: bool, runs: &[StyleRun]);
    fn frame(&self, data: &str, cols: i32, rows: i32, snapshot: bool);
}

/// In-process screen consumer. As with [`Output`], callbacks are serialized
/// under the console lock: copy borrowed data, never re-enter or panic.
/// `scroll` queues main-page history. A complete grid of zero-based `row`
/// calls, including blank rows, precedes each `present`. Wake the UI only
/// on `present`; intermediate screen updates can be coalesced.
pub trait Display: Sync {
    /// Discard preceding main-page scrolls at the next `present` (ED 3).
    fn clear_scrollback(&self);
    fn scroll(&self, text: &str, wrapped: bool, runs: &[StyleRun]);
    fn row(&self, index: u16, text: &str, wrapped: bool, runs: &[StyleRun]);
    fn present(&self, frame: Frame);
}

/// Committed active page. Dimensions and zero-based cursor position are in cells.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Frame {
    pub cols: u16,
    pub rows: u16,
    pub x: u16,
    pub y: u16,
    /// 0 hidden, 1 block, 2 underscore, 3 bar.
    pub cursor: u8,
    /// Bits 0..=12: alternate page, reverse video, bracketed paste, application
    /// cursor, application keypad, backarrow, focus, click, drag, motion,
    /// SGR mouse, UTF-8 mouse, alternate scroll.
    pub modes: u32,
    pub activity: super::Activity,
    pub percent: u8,
}
const _: () = assert!(size_of::<Frame>() == 20);

/// Start of a style within a row, measured in UTF-8 bytes.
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

pub(super) enum Callbacks {
    Headless,
    Persistent(&'static dyn Output, Option<&'static dyn History>),
    Local(&'static dyn Display),
}
static CALLBACKS: OnceLock<Callbacks> = OnceLock::new();

pub(super) fn install(callbacks: Callbacks) {
    assert!(
        CALLBACKS.set(callbacks).is_ok(),
        "only one console per process"
    );
}

pub(super) fn is_local() -> bool {
    matches!(CALLBACKS.get(), Some(Callbacks::Local(_)))
}

fn display() -> &'static dyn Display {
    let Some(&Callbacks::Local(display)) = CALLBACKS.get() else {
        unreachable!("local mode")
    };
    display
}

fn output() -> &'static dyn Output {
    let Some(&Callbacks::Persistent(output, _)) = CALLBACKS.get() else {
        unreachable!("persistent mode")
    };
    output
}

fn history() -> &'static dyn History {
    let Some(&Callbacks::Persistent(_, Some(history))) = CALLBACKS.get() else {
        unreachable!("history enabled")
    };
    history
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
    output().enqueue(unsafe { borrowed(data, len) }, snapshot)
}
#[unsafe(no_mangle)]
extern "C" fn rc_activity(kind: u8, percent: u8, initial: bool) -> bool {
    output().activity(kind, percent, initial)
}
#[unsafe(no_mangle)]
extern "C" fn rc_history_boundary() {
    output().boundary()
}
#[unsafe(no_mangle)]
extern "C" fn rc_abort_stream() {
    output().abort()
}
#[unsafe(no_mangle)]
extern "C" fn rc_drain() {
    output().drain()
}
#[unsafe(no_mangle)]
extern "C" fn rc_clear_scrollback() {
    if is_local() {
        display().clear_scrollback();
    } else {
        history().clear_scrollback();
    }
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
unsafe extern "C" fn rc_display_line(
    index: i32,
    data: *const u8,
    len: usize,
    wrapped: bool,
    runs: *const StyleRun,
    count: usize,
) {
    // The same native serializer lends UTF-8 rows and runs to both consumers.
    let text = unsafe { std::str::from_utf8_unchecked(borrowed(data, len)) };
    let runs = unsafe { borrowed(runs, count) };
    if index < 0 {
        display().scroll(text, wrapped, runs);
    } else {
        display().row(index as u16, text, wrapped, runs);
    }
}
#[unsafe(no_mangle)]
extern "C" fn rc_present(frame: &Frame) {
    display().present(*frame)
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
