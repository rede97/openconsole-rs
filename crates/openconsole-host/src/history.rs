use serde_json::{Value, json};
use std::collections::VecDeque;
use std::io::{self, Write};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

const MAX_SEGMENT: usize = 16 << 20;

#[derive(Clone, Copy)]
enum Kind {
    Snapshot(i32, i32),
    Delta(i32, i32),
    Resize(i32, i32),
    Line(bool),
}

struct Event {
    kind: Kind,
    data: Box<str>,
}

// A group ends at a safe frame boundary. Its line/resize events must never
// become visible independently, even when a reader races a console write.
type Group = Arc<[Event]>;

#[derive(Clone)]
struct Segment {
    generation: u64,
    bytes: usize,
    groups: Vec<Group>,
}

// Charge logical record storage, including Arc counters and the references
// held by the containers. In particular, empty lines are not free.
const ARC_COUNTERS: usize = 2 * size_of::<usize>();
const GROUP_COST: usize = size_of::<Group>() + ARC_COUNTERS;
const SEGMENT_COST: usize = size_of::<Segment>() + size_of::<Arc<Segment>>() + ARC_COUNTERS;

#[derive(Clone, Copy, Default)]
struct Stats {
    budget_bytes: usize,
    stored_bytes: usize,
    pending_bytes: usize,
    evicted_segments: u64,
    gaps: u64,
}

struct Store {
    stats: Stats,
    segments: VecDeque<Arc<Segment>>,
    pending: Vec<Event>,
    need_snapshot: bool,
    delta_bytes: usize,
}

impl Store {
    fn new(budget_bytes: usize) -> Self {
        Self {
            stats: Stats {
                budget_bytes,
                ..Stats::default()
            },
            segments: VecDeque::new(),
            pending: Vec::new(),
            need_snapshot: true,
            delta_bytes: 0,
        }
    }

    fn checkpoint(&self) -> bool {
        let threshold = (self.stats.budget_bytes / 4).clamp(4096, 128 << 10);
        self.need_snapshot || self.delta_bytes >= threshold
    }

    fn gap(&mut self) {
        self.pending = Vec::new();
        self.stats.pending_bytes = 0;
        self.stats.gaps += 1;
        self.need_snapshot = true;
    }

    fn record(&mut self, kind: Kind, data: &str) {
        let snapshot = matches!(kind, Kind::Snapshot(..));
        if self.need_snapshot && !snapshot {
            return;
        }
        let initial = self.need_snapshot;
        let first = self.pending.first().map(|event| event.kind);
        let new_segment = snapshot || matches!(first, Some(Kind::Snapshot(..)));
        let delta = matches!(kind, Kind::Delta(..));
        let has_updates = self.pending.len() > usize::from(new_segment);
        if delta && data.is_empty() && !has_updates {
            return;
        }

        let base = if new_segment {
            0
        } else {
            self.segments.back().unwrap().bytes
        };
        let mut cost = size_of::<Event>() + data.len();
        if self.pending.is_empty() {
            cost += GROUP_COST;
        }
        if snapshot {
            cost += SEGMENT_COST;
        }
        if cost > MAX_SEGMENT - base - self.stats.pending_bytes {
            self.gap();
            return;
        }

        let event = Event {
            kind,
            data: data.into(),
        };
        self.stats.pending_bytes += cost;
        if snapshot {
            self.need_snapshot = false;
            self.delta_bytes = 0;
        }
        // Initial and recovery snapshots are immediately useful. A periodic
        // snapshot repeats the last committed state: keep it private until a
        // real update, or it could evict the only scrollback on a tiny budget.
        if !initial && !delta {
            self.pending.push(event);
            return;
        }
        let group: Group = if self.pending.is_empty() {
            Arc::new([event])
        } else {
            self.pending.push(event);
            std::mem::take(&mut self.pending).into()
        };
        let bytes = std::mem::take(&mut self.stats.pending_bytes);
        if new_segment {
            let header = SEGMENT_COST + GROUP_COST + size_of::<Event>();
            self.delta_bytes = bytes - header - group[0].data.len();
            self.segments.push_back(Arc::new(Segment {
                generation: self.stats.gaps,
                bytes,
                groups: vec![group],
            }));
        } else {
            // A concurrent view only forces a copy of the group references,
            // never the payloads or the potentially many lines in a group.
            let tail = Arc::make_mut(self.segments.back_mut().unwrap());
            tail.groups.push(group);
            tail.bytes += bytes;
            self.delta_bytes += bytes;
        }
        self.stats.stored_bytes += bytes;
        while self.stats.stored_bytes > self.stats.budget_bytes && self.segments.len() > 1 {
            self.stats.stored_bytes -= self.segments.pop_front().unwrap().bytes;
            self.stats.evicted_segments += 1;
        }
    }

    fn view(&self, limit: Option<usize>) -> View {
        let mut remaining = limit.unwrap_or(usize::MAX);
        let mut count = 0;
        for segment in self.segments.iter().rev() {
            if count != 0 && segment.bytes > remaining {
                break;
            }
            remaining = remaining.saturating_sub(segment.bytes);
            count += 1;
        }
        View {
            stats: self.stats,
            segments: self
                .segments
                .range(self.segments.len() - count..)
                .cloned()
                .collect(),
        }
    }
}

// Console -> HISTORY. Readers release HISTORY before serialization or I/O.
static HISTORY: OnceLock<Mutex<Store>> = OnceLock::new();

pub fn init(budget: usize) {
    if budget != 0 {
        HISTORY.get_or_init(|| Mutex::new(Store::new(budget)));
    }
}

fn store() -> Option<MutexGuard<'static, Store>> {
    HISTORY.get().map(|history| history.lock().unwrap())
}

pub fn info() -> Value {
    let (stats, segments) = store()
        .map(|s| (s.stats, s.segments.len()))
        .unwrap_or_default();
    json!({
        "budget_bytes": stats.budget_bytes,
        "stored_bytes": stats.stored_bytes,
        "pending_bytes": stats.pending_bytes,
        "segments": segments,
        "evicted_segments": stats.evicted_segments,
        "gaps": stats.gaps,
    })
}

#[unsafe(no_mangle)]
extern "C" fn rc_history_checkpoint() -> bool {
    store().is_some_and(|s| s.checkpoint())
}

#[unsafe(no_mangle)]
extern "C" fn rc_history_gap() {
    if let Some(mut history) = store() {
        history.gap();
    }
}

#[unsafe(no_mangle)]
extern "C" fn rc_history_resize(cols: i32, rows: i32) {
    if let Some(mut history) = store() {
        history.record(Kind::Resize(cols, rows), "");
    }
}

unsafe fn capture(kind: Kind, data: *const u8, len: usize) {
    if let Some(mut history) = store() {
        let text = if len == 0 {
            ""
        } else {
            // SAFETY: the native serializer lends valid UTF-8 for this call.
            unsafe { std::str::from_utf8_unchecked(std::slice::from_raw_parts(data, len)) }
        };
        history.record(kind, text);
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rc_history_line(data: *const u8, len: usize, wrapped: bool) {
    unsafe { capture(Kind::Line(wrapped), data, len) };
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rc_history_frame(
    data: *const u8,
    len: usize,
    cols: i32,
    rows: i32,
    snapshot: bool,
) {
    let kind = if snapshot {
        Kind::Snapshot(cols, rows)
    } else {
        Kind::Delta(cols, rows)
    };
    unsafe { capture(kind, data, len) };
}

#[derive(Default)]
pub struct View {
    stats: Stats,
    segments: Vec<Arc<Segment>>,
}

pub fn view(limit: Option<usize>) -> View {
    store().map(|s| s.view(limit)).unwrap_or_default()
}

impl View {
    pub fn write(&self, mut out: impl Write, json: bool) -> io::Result<()> {
        if json {
            return self.write_json(&mut out);
        }
        let mut wrapped = false;
        let mut generation = 0;
        for segment in &self.segments {
            if wrapped && generation != segment.generation {
                writeln!(out)?;
                wrapped = false;
            }
            generation = segment.generation;
            for event in segment.groups.iter().flat_map(|group| group.iter()) {
                if let Kind::Line(continues) = event.kind {
                    // Native MeasureRight already excludes a wide glyph's
                    // padding cell. Actual spaces on forced wraps are text.
                    let text = if continues {
                        &*event.data
                    } else {
                        event.data.trim_end_matches(' ')
                    };
                    write_text(&mut out, text, false)?;
                    wrapped = continues;
                    if !wrapped {
                        writeln!(out)?;
                    }
                }
            }
        }
        if wrapped {
            writeln!(out)?;
        }
        Ok(())
    }

    fn write_json(&self, out: &mut impl Write) -> io::Result<()> {
        let stats = self.stats;
        write!(
            out,
            concat!(
                r#"{{"budget_bytes":{},"stored_bytes":{},"pending_bytes":{},"#,
                r#""evicted_segments":{},"gaps":{},"segments":["#
            ),
            stats.budget_bytes,
            stats.stored_bytes,
            stats.pending_bytes,
            stats.evicted_segments,
            stats.gaps,
        )?;
        for (i, segment) in self.segments.iter().enumerate() {
            if i != 0 {
                out.write_all(b",")?;
            }
            write!(
                out,
                r#"{{"generation":{},"bytes":{},"events":["#,
                segment.generation, segment.bytes,
            )?;
            for (j, event) in segment.groups.iter().flat_map(|g| g.iter()).enumerate() {
                if j != 0 {
                    out.write_all(b",")?;
                }
                match event.kind {
                    Kind::Snapshot(cols, rows) | Kind::Delta(cols, rows) => {
                        let kind = if matches!(event.kind, Kind::Snapshot(..)) {
                            "snapshot"
                        } else {
                            "delta"
                        };
                        write!(
                            out,
                            r#"{{"kind":"{kind}","cols":{cols},"rows":{rows},"data":""#
                        )?;
                    }
                    Kind::Resize(cols, rows) => {
                        write!(out, r#"{{"kind":"resize","cols":{cols},"rows":{rows}}}"#)?;
                        continue;
                    }
                    Kind::Line(wrapped) => {
                        write!(out, r#"{{"kind":"line","wrapped":{wrapped},"data":""#)?;
                    }
                }
                write_text(out, &event.data, true)?;
                out.write_all(b"\"}")?;
            }
            out.write_all(b"]}")?;
        }
        out.write_all(b"]}")
    }
}

// JSON also needs DEL and C1 escaped for terminal output. Stream unmodified
// spans directly, without allocating a second (possibly expanded) frame.
fn write_text(out: &mut impl Write, text: &str, json: bool) -> io::Result<()> {
    let mut start = 0;
    for (i, ch) in text.char_indices() {
        if ch.is_control() || json && matches!(ch, '"' | '\\') {
            out.write_all(&text.as_bytes()[start..i])?;
            if json {
                write!(out, "\\u{:04x}", ch as u32)?;
            } else {
                out.write_all("�".as_bytes())?;
            }
            start = i + ch.len_utf8();
        }
    }
    out.write_all(&text.as_bytes()[start..])
}

#[cfg(test)]
mod tests {
    use super::*;
    use Kind::*;

    fn plain(view: &View) -> String {
        let mut output = Vec::new();
        view.write(&mut output, false).unwrap();
        String::from_utf8(output).unwrap()
    }

    fn timeline(view: &View) -> Value {
        let mut output = Vec::new();
        view.write(&mut output, true).unwrap();
        let text = std::str::from_utf8(&output).unwrap();
        assert!(!text.chars().any(char::is_control));
        serde_json::from_str(text).unwrap()
    }

    #[test]
    fn views_publish_whole_frames_and_escape_controls() {
        let mut store = Store::new(1 << 20);
        let screen = "\x1b[2J\"\\\0\u{9b}屏幕";
        store.record(Snapshot(80, 25), screen);
        store.record(Line(true), "前文 ");
        store.record(Line(false), "界\x07\r\n\x7f\u{85}   ");
        store.record(Resize(100, 20), "");
        let earlier = store.view(None);
        store.record(Delta(100, 20), "\x1b[1;1H新");

        assert_eq!(plain(&earlier), "");
        let first = json!({"kind":"snapshot", "cols":80, "rows":25, "data":screen});
        assert_eq!(timeline(&earlier)["segments"][0]["events"], json!([first]));
        let current = store.view(None);
        assert_eq!(plain(&current), "前文 界�����\n");
        assert_eq!(
            timeline(&current)["segments"][0]["events"],
            json!([
                first,
                {"kind":"line", "data":"前文 ", "wrapped":true},
                {"kind":"line", "data":"界\x07\r\n\x7f\u{85}   ", "wrapped":false},
                {"kind":"resize", "cols":100, "rows":20},
                {"kind":"delta", "cols":100, "rows":20, "data":"\x1b[1;1H新"}
            ])
        );
    }

    #[test]
    fn tiny_budget_keeps_last_scroll_until_a_real_update() {
        let mut store = Store::new(1);
        let large = "a".repeat(4096);
        store.record(Snapshot(80, 25), &large);
        assert!(!store.checkpoint());
        store.record(Line(false), "old");
        store.record(Delta(80, 25), &large);
        assert!(store.checkpoint());
        store.record(Snapshot(80, 25), &large);
        assert!(!store.checkpoint());
        store.record(Delta(80, 25), "");
        store.record(Line(false), "new");
        let old = store.view(None);
        assert!(old.stats.pending_bytes > large.len());
        assert_eq!(old.stats.evicted_segments, 0);

        store.record(Delta(80, 25), "");
        let current = store.view(None);
        assert_eq!(plain(&old), "old\n");
        assert_eq!(plain(&current), "new\n");
        assert_eq!(current.stats.evicted_segments, 1);
        assert_eq!(current.stats.pending_bytes, 0);
        assert_eq!(current.stats.stored_bytes, current.segments[0].bytes);
        assert!(!store.checkpoint());
    }

    #[test]
    fn limit_selects_a_suffix_of_independent_segments() {
        let mut store = Store::new(1 << 20);
        for text in ["a", "b", "c"] {
            store.record(Snapshot(80, 25), text);
            store.record(Line(text != "c"), text);
            store.record(Delta(80, 25), "d");
        }
        let last_two = store.segments.iter().skip(1).map(|s| s.bytes).sum();
        assert_eq!(plain(&store.view(None)), "abc\n");
        assert_eq!(plain(&store.view(Some(last_two))), "bc\n");
        assert_eq!(plain(&store.view(Some(last_two - 1))), "c\n");
        let newest = timeline(&store.view(Some(0)));
        assert_eq!(newest["segments"][0]["events"][0]["kind"], "snapshot");
        assert_eq!(newest["segments"][0]["events"][0]["data"], "c");
    }

    #[test]
    fn overflow_drops_only_uncommitted_events_then_resynchronizes() {
        let mut store = Store::new(1 << 20);
        store.record(Snapshot(80, 25), "s");
        store.record(Line(true), "before");
        store.record(Delta(80, 25), "d");
        store.record(Line(false), "uncommitted");
        let huge = "x".repeat(MAX_SEGMENT);
        // This group would fit by itself, but not with the committed prefix.
        let frame_len = MAX_SEGMENT - store.stats.pending_bytes - size_of::<Event>();
        store.record(Delta(80, 25), &huge[..frame_len]);
        assert!(store.checkpoint());
        store.record(Delta(80, 25), "orphan");
        store.record(Snapshot(80, 25), &huge);
        assert!(store.checkpoint());
        assert_eq!(store.stats.pending_bytes, 0);
        assert_eq!(store.stats.gaps, 2);
        store.record(Snapshot(80, 25), "recovered");
        store.record(Line(false), "after");
        store.record(Delta(80, 25), "");
        let view = store.view(None);
        assert_eq!(plain(&view), "before\nafter\n");
        let json = timeline(&view);
        assert_eq!(json["segments"][0]["events"][2]["data"], "d");
        assert_eq!(json["segments"][1]["events"][0]["data"], "recovered");
        assert_eq!(json["segments"][1]["generation"], 2);
    }
}
