use std::ffi::c_void;
use std::io;
use std::mem::MaybeUninit;

// Matches ScreenSnapshot in native/replay.cpp. The native string owns data,
// not the console buffer, so disconnects and slow writes can't pin its lock.
#[repr(C)]
struct ScreenSnapshot {
    cols: i32,
    rows: i32,
    x: i32,
    y: i32,
    visible: bool,
    alternate: bool,
    data: *const u8,
    len: usize,
    storage: *mut c_void,
}

unsafe extern "C" {
    fn rc_capture(result: *mut ScreenSnapshot) -> i32;
    fn rc_release_capture(storage: *mut c_void);
}

impl Drop for ScreenSnapshot {
    fn drop(&mut self) {
        // SAFETY: rc_capture transferred sole ownership on success.
        unsafe { rc_release_capture(self.storage) };
    }
}

/// A capture of the active page, owned independently of the console lock.
/// Coordinates are zero-based. The capture does not include color or scrollback.
pub struct Screen(ScreenSnapshot);

impl Screen {
    /// Grid width and height in character cells.
    pub fn size(&self) -> (i32, i32) {
        (self.0.cols, self.0.rows)
    }
    /// Cursor column, row, and visibility.
    pub fn cursor(&self) -> (i32, i32, bool) {
        (self.0.x, self.0.y, self.0.visible)
    }
    /// Whether the capture came from the alternate page.
    pub fn alternate(&self) -> bool {
        self.0.alternate
    }
    /// Sanitized UTF-8 text with one LF per visible row.
    pub fn text(&self) -> &str {
        // The capture owns this native UTF-8 string until ScreenSnapshot::drop.
        unsafe {
            std::str::from_utf8_unchecked(std::slice::from_raw_parts(self.0.data, self.0.len))
        }
    }
}

pub(super) fn capture() -> io::Result<Screen> {
    let mut result = MaybeUninit::uninit();
    let hr = unsafe { rc_capture(result.as_mut_ptr()) };
    if hr < 0 {
        return Err(io::Error::other(format!(
            "screen capture failed: 0x{hr:08x}"
        )));
    }
    // SAFETY: rc_capture initializes all fields and transfers ownership on success.
    Ok(Screen(unsafe { result.assume_init() }))
}
