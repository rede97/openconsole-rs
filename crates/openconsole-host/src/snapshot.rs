use std::ffi::c_void;
use std::io::{self, Write};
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

pub fn write(out: &mut impl Write, json: bool) -> io::Result<()> {
    let mut result = MaybeUninit::uninit();
    let hr = unsafe { rc_capture(result.as_mut_ptr()) };
    if hr < 0 {
        return Err(io::Error::other(format!(
            "screen capture failed: 0x{hr:08x}"
        )));
    }
    // SAFETY: success initializes every field and lends sanitized UTF-8
    // through the lifetime of screen. Only row separators are controls.
    let screen = unsafe { result.assume_init() };
    let text = unsafe { std::slice::from_raw_parts(screen.data, screen.len) };
    if !json {
        return out.write_all(text);
    }
    write!(
        out,
        concat!(
            r#"{{"cols":{},"rows":{},"page":"{}","#,
            r#""cursor":{{"x":{},"y":{},"visible":{}}},"text":"#,
        ),
        screen.cols,
        screen.rows,
        if screen.alternate {
            "alternate"
        } else {
            "main"
        },
        screen.x,
        screen.y,
        screen.visible,
    )?;
    serde_json::to_writer(&mut *out, unsafe { std::str::from_utf8_unchecked(text) })?;
    out.write_all(b"}\n")
}
