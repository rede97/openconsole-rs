use openconsole_rs_core::{Style, StyleRun};
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::io::{self, Write};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

const MAX_SEGMENT: usize = 16 << 20;
const MAX_PAGE_ROWS: usize = 128;
const MAX_PAGE_TEXT: usize = 128 << 10;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Boundary {
    pub sequence: u64,
    pub generation: u64,
    pub oldest_line_id: u64,
    pub next_line_id: u64,
}

#[derive(Clone, Copy)]
enum Kind {
    Snapshot(i32, i32),
    Delta(i32, i32),
    Resize(i32, i32),
    Line(bool),
}

const _: () = assert!(MAX_SEGMENT <= 1 << 24);

// A retained offset fits in 24 bits. The low byte indexes the segment's
// palette, or introduces four literal words once the palette is full.
const LITERAL: u8 = 255;
type Palette = Option<Arc<Vec<Style>>>;

// Only the writer needs a reverse lookup. New entries stay private until
// the frame commits; readers pin only the immutable palette and their groups.
#[derive(Default)]
struct StyleEncoder {
    entries: Vec<Style>,
    ids: HashMap<Style, u8>,
    words: Vec<u32>,
}

impl StyleEncoder {
    fn reset(&mut self) {
        self.entries.clear();
        self.ids.clear();
    }

    fn intern(&mut self, style: Style) -> u8 {
        // Typical logs reuse only a handful of colors. Scan that small
        // contiguous palette before paying for a hash table on every run.
        const LINEAR: usize = 16;
        if self.entries.len() < LINEAR {
            if let Some(i) = self.entries.iter().position(|s| *s == style) {
                return i as u8;
            }
            let id = self.entries.len() as u8;
            self.entries.push(style);
            if self.entries.len() == LINEAR {
                self.ids
                    .extend(self.entries.iter().enumerate().map(|(i, &s)| (s, i as u8)));
            }
            return id;
        }
        if self.entries.len() == LITERAL as usize {
            return self.ids.get(&style).copied().unwrap_or(LITERAL);
        }
        *self.ids.entry(style).or_insert_with(|| {
            let id = self.entries.len() as u8;
            self.entries.push(style);
            id
        })
    }

    fn encode(&mut self, runs: &[StyleRun]) -> usize {
        self.words.clear();
        let before = self.entries.len();
        for &StyleRun { offset, style } in runs {
            let id = self.intern(style);
            self.words.push((offset << 8) | u32::from(id));
            if id == LITERAL {
                self.words.extend([
                    style.flags,
                    style.fg as u32,
                    style.bg as u32,
                    style.underline as u32,
                ]);
            }
        }
        let mut bytes = self.words.len() * size_of::<u32>()
            + (self.entries.len() - before) * size_of::<Style>();
        if before == 0 && !self.entries.is_empty() {
            bytes += ARC_COUNTERS + size_of::<Vec<Style>>();
        }
        bytes
    }

    fn publish(&mut self, palette: &mut Palette) {
        let published = palette.as_ref().map_or(0, |p| p.len());
        if published < self.entries.len() {
            Arc::make_mut(palette.get_or_insert_with(Arc::default))
                .extend_from_slice(&self.entries[published..]);
        }
    }
}

struct Event {
    kind: Kind,
    data: Box<str>,
    runs: Box<[u32]>,
    run_count: u32,
}

impl Event {
    // Page limits apply to expanded runs, not their compressed representation.
    fn payload_size(&self) -> usize {
        self.data.len() + self.run_count as usize * size_of::<StyleRun>()
    }

    fn write_runs(&self, out: &mut impl Write, palette: &Palette) -> io::Result<()> {
        if self.runs.is_empty() {
            return Ok(());
        }
        out.write_all(br#","runs":["#)?;
        let mut words = self.runs.iter().copied();
        for i in 0..self.run_count {
            if i != 0 {
                out.write_all(b",")?;
            }
            let word = words.next().unwrap();
            let id = word as u8;
            let style = if id == LITERAL {
                Style {
                    flags: words.next().unwrap(),
                    fg: words.next().unwrap() as i32,
                    bg: words.next().unwrap() as i32,
                    underline: words.next().unwrap() as i32,
                }
            } else {
                palette.as_ref().unwrap()[id as usize]
            };
            write!(
                out,
                "[{},{},{},{},{}]",
                word >> 8,
                style.flags,
                style.fg,
                style.bg,
                style.underline
            )?;
        }
        out.write_all(b"]")
    }
}

// A group ends at a safe frame boundary. Its line/resize events must never
// become visible independently, even when a reader races a console write.
type Group = Arc<[Event]>;

#[derive(Clone)]
struct Segment {
    generation: u64,
    bytes: usize,
    groups: Vec<Group>,
    palette: Palette,
}

// Both offsets fit in u32 because the entire segment is at most MAX_SEGMENT.
struct LineIndex {
    group: u32,
    event: u32,
}

// Keep the index out of the shared timeline: a concurrent View must not
// force the writer to copy every line index when appending a frame.
struct IndexedSegment {
    segment: Arc<Segment>,
    first_line_id: u64,
    lines: Vec<LineIndex>,
}

// Charge logical record storage, including Arc counters and the references
// held by the containers. In particular, empty lines are not free.
const ARC_COUNTERS: usize = 2 * size_of::<usize>();
const GROUP_COST: usize = size_of::<Group>() + ARC_COUNTERS;
const SEGMENT_COST: usize = size_of::<Segment>() + size_of::<IndexedSegment>() + ARC_COUNTERS;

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
    segments: VecDeque<IndexedSegment>,
    sequence: u64,
    generation_start: u64,
    // First event following the latest ED 3 in this uncommitted group.
    clear_at: Option<usize>,
    next_line_id: u64,
    pending: Vec<Event>,
    styles: StyleEncoder,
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
            sequence: 0,
            generation_start: 0,
            clear_at: None,
            next_line_id: 0,
            pending: Vec::new(),
            styles: StyleEncoder::default(),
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
        self.styles.reset();
        self.stats.pending_bytes = 0;
        self.stats.gaps += 1;
        self.generation_start = self.next_line_id;
        self.clear_at = None;
        self.need_snapshot = true;
    }

    fn clear_scrollback(&mut self) {
        self.clear_at = Some(self.pending.len());
    }

    fn record(&mut self, kind: Kind, data: &str) {
        self.record_styled(kind, data, &[]);
    }

    fn record_styled(&mut self, kind: Kind, data: &str, runs: &[StyleRun]) {
        let snapshot = matches!(kind, Kind::Snapshot(..));
        if self.need_snapshot && !snapshot {
            return;
        }
        let initial = self.need_snapshot;
        let first = self.pending.first().map(|event| event.kind);
        let new_segment = snapshot || matches!(first, Some(Kind::Snapshot(..)));
        let delta = matches!(kind, Kind::Delta(..));
        let has_updates = self.pending.len() > usize::from(new_segment);
        if delta && data.is_empty() && !has_updates && self.clear_at.is_none() {
            return;
        }

        let base = if new_segment {
            0
        } else {
            self.segments.back().unwrap().segment.bytes
        };
        let mut cost = size_of::<Event>() + data.len();
        if matches!(kind, Kind::Line(_)) {
            cost += size_of::<LineIndex>();
        }
        if self.pending.is_empty() {
            cost += GROUP_COST;
        }
        if snapshot {
            cost += SEGMENT_COST;
            self.styles.reset();
        }
        cost += self.styles.encode(runs);
        if cost > MAX_SEGMENT - base - self.stats.pending_bytes {
            self.gap();
            return;
        }

        let event = Event {
            kind,
            data: data.into(),
            runs: self.styles.words.as_slice().into(),
            run_count: runs.len() as u32,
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
            self.segments.push_back(IndexedSegment {
                segment: Arc::new(Segment {
                    generation: self.stats.gaps,
                    bytes: 0,
                    groups: Vec::with_capacity(1),
                    palette: None,
                }),
                first_line_id: self.next_line_id,
                lines: Vec::new(),
            });
        } else {
            self.delta_bytes += bytes;
        }

        let tail = self.segments.back_mut().unwrap();
        let segment = Arc::make_mut(&mut tail.segment);
        self.styles.publish(&mut segment.palette);
        let clear_at = self.clear_at.take();
        for (event, entry) in group.iter().enumerate() {
            if clear_at == Some(event) {
                // ED 3 limits navigation, not the opt-in timeline export.
                // Keep line IDs monotonic so late pages cannot resurrect rows.
                self.generation_start = self.next_line_id;
            }
            if matches!(entry.kind, Kind::Line(_)) {
                tail.lines.push(LineIndex {
                    group: segment.groups.len() as u32,
                    event: event as u32,
                });
                self.next_line_id += 1;
            }
        }
        segment.groups.push(group);
        segment.bytes += bytes;
        self.sequence += 1;
        self.stats.stored_bytes += bytes;
        while self.stats.stored_bytes > self.stats.budget_bytes && self.segments.len() > 1 {
            self.stats.stored_bytes -= self.segments.pop_front().unwrap().segment.bytes;
            self.stats.evicted_segments += 1;
        }
    }

    fn boundary(&self) -> Boundary {
        let retained = self.segments.front().map_or(0, |s| s.first_line_id);
        Boundary {
            sequence: self.sequence,
            generation: self.stats.gaps,
            oldest_line_id: self.generation_start.max(retained),
            next_line_id: self.next_line_id,
        }
    }

    fn page(&self, generation: u64, before: u64, rows: usize) -> Page {
        let boundary = self.boundary();
        let mut page = Page {
            boundary,
            before,
            lines: Vec::new(),
        };
        if generation != boundary.generation
            || before <= boundary.oldest_line_id
            || before > boundary.next_line_id
        {
            return page;
        }

        let first = boundary
            .oldest_line_id
            .max(before.saturating_sub(rows.min(MAX_PAGE_ROWS) as u64));
        page.lines.reserve_exact((before - first) as usize);
        let mut end = before;
        let mut bytes = 0;
        while end > first {
            // Equal starts are common with screen-only updates. Skip all
            // segments without a line below the exclusive cursor in one seek.
            let n = self.segments.partition_point(|s| s.first_line_id < end);
            let segment = &self.segments[n - 1];
            let start = segment.first_line_id.max(first);
            let lo = (start - segment.first_line_id) as usize;
            let hi = (end - segment.first_line_id) as usize;
            for line in segment.lines[lo..hi].iter().rev() {
                let group = &segment.segment.groups[line.group as usize];
                let event = line.event as usize;
                bytes += group[event].payload_size();
                if bytes > MAX_PAGE_TEXT && !page.lines.is_empty() {
                    return page;
                }
                page.lines
                    .push((Arc::clone(group), event, segment.segment.palette.clone()));
            }
            end = start;
        }
        page
    }

    fn view(&self, limit: Option<usize>) -> View {
        let mut remaining = limit.unwrap_or(usize::MAX);
        let mut count = 0;
        for indexed in self.segments.iter().rev() {
            if count != 0 && indexed.segment.bytes > remaining {
                break;
            }
            remaining = remaining.saturating_sub(indexed.segment.bytes);
            count += 1;
        }
        View {
            stats: self.stats,
            segments: self
                .segments
                .range(self.segments.len() - count..)
                .map(|s| Arc::clone(&s.segment))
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

pub(crate) fn enabled() -> bool {
    HISTORY.get().is_some()
}

pub(crate) fn boundary() -> Boundary {
    store().map(|s| s.boundary()).unwrap_or_default()
}

pub(crate) fn write_page(
    out: impl Write,
    session_id: &str,
    generation: u64,
    before: u64,
    rows: usize,
) -> io::Result<()> {
    let page = store()
        .map(|s| s.page(generation, before, rows))
        .unwrap_or_default();
    page.write(out, session_id)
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

pub(crate) struct Recorder;

impl openconsole_rs_core::History for Recorder {
    fn clear_scrollback(&self) {
        store().unwrap().clear_scrollback();
    }

    fn checkpoint(&self) -> bool {
        store().unwrap().checkpoint()
    }

    fn gap(&self) {
        store().unwrap().gap();
    }

    fn resize(&self, cols: i32, rows: i32) {
        store().unwrap().record(Kind::Resize(cols, rows), "");
    }

    fn line(&self, text: &str, wrapped: bool, runs: &[StyleRun]) {
        store()
            .unwrap()
            .record_styled(Kind::Line(wrapped), text, runs);
    }

    fn frame(&self, text: &str, cols: i32, rows: i32, snapshot: bool) {
        let kind = if snapshot {
            Kind::Snapshot(cols, rows)
        } else {
            Kind::Delta(cols, rows)
        };
        store().unwrap().record(kind, text);
    }
}

#[derive(Default)]
struct Page {
    boundary: Boundary,
    before: u64,
    // Newest first, so the byte limit always preserves a contiguous suffix.
    lines: Vec<(Group, usize, Palette)>,
}

impl Page {
    fn write(&self, mut out: impl Write, session_id: &str) -> io::Result<()> {
        out.write_all(br#"{"session_id":""#)?;
        write_text(&mut out, session_id, true)?;
        write!(
            out,
            concat!(
                r#"","generation":{},"sequence":{},"#,
                r#""oldest_line_id":{},"next_line_id":{},"lines":["#
            ),
            self.boundary.generation,
            self.boundary.sequence,
            self.boundary.oldest_line_id,
            self.boundary.next_line_id,
        )?;
        let first = self.before - self.lines.len() as u64;
        for (i, (group, event, palette)) in self.lines.iter().rev().enumerate() {
            if i != 0 {
                out.write_all(b",")?;
            }
            let line_id = first + i as u64;
            let entry = &group[*event];
            let Kind::Line(wrapped) = entry.kind else {
                unreachable!()
            };
            write!(out, r#"{{"line_id":{line_id},"text":""#)?;
            write_text(&mut out, &entry.data, true)?;
            write!(out, r#"","wrapped":{wrapped}"#)?;
            entry.write_runs(&mut out, palette)?;
            out.write_all(b"}")?;
        }
        out.write_all(b"]}")
    }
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
                out.write_all(b"\"")?;
                event.write_runs(out, &segment.palette)?;
                out.write_all(b"}")?;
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

    fn page_json(page: &Page) -> Value {
        let mut output = Vec::new();
        page.write(&mut output, "0123456789abcdef0123456789abcdef")
            .unwrap();
        assert!(!output.contains(&b'\n'));
        serde_json::from_slice(&output).unwrap()
    }

    #[test]
    fn style_changes_are_atomic_budgeted_and_never_replayed_as_input() {
        let mut store = Store::new(1 << 20);
        store.record(Snapshot(80, 25), "screen");
        let run = StyleRun {
            offset: 3,
            style: Style {
                flags: 0x301,
                fg: 0x01010203,
                bg: 4,
                underline: 196,
            },
        };
        let text = "界a\"b";
        store.record_styled(Line(false), text, &[run]);
        assert_eq!(store.boundary().next_line_id, 0);
        assert_eq!(
            store.stats.pending_bytes,
            GROUP_COST
                + size_of::<Event>()
                + size_of::<LineIndex>()
                + text.len()
                + ARC_COUNTERS
                + size_of::<Vec<Style>>()
                + size_of::<Style>()
                + size_of::<u32>()
        );
        store.record(Delta(80, 25), "d");
        let expected = json!([[3, 769, 0x01010203, 4, 196]]);
        let page = page_json(&store.page(0, 1, 1));
        assert_eq!(page["lines"][0]["text"], text);
        assert_eq!(page["lines"][0]["runs"], expected);
        let view = store.view(None);
        assert_eq!(
            timeline(&view)["segments"][0]["events"][1]["runs"],
            expected
        );
        assert_eq!(plain(&view), "界a\"b\n");
    }

    fn color_run(offset: u32, color: i32) -> StyleRun {
        StyleRun {
            offset,
            style: Style {
                flags: 0x305,
                fg: color,
                bg: -1,
                underline: 0,
            },
        }
    }

    #[test]
    fn palette_is_shared_across_frames_but_pinned_by_exports() {
        let mut store = Store::new(1);
        store.record(Snapshot(80, 25), "s");
        let red = color_run(0, 1);
        let blue = color_run(1, 4);
        store.record_styled(Line(false), "a", &[red]);
        store.record(Delta(80, 25), "");
        let first_page = store.page(0, 1, 1);
        let first_view = store.view(None);
        store.record_styled(Line(false), "ab", &[red, blue]);
        store.record(Delta(80, 25), "");
        let second_page = store.page(0, 2, 2);
        let second_view = store.view(None);

        // The next checkpoint assigns index zero to a different color. Neither
        // appending to the active palette nor evicting it can change old pages.
        store.record(Snapshot(80, 25), "next");
        store.record_styled(Line(false), "c", &[color_run(0, 2)]);
        store.record(Delta(80, 25), "");
        assert_eq!(store.boundary().oldest_line_id, 2);
        let a = json!([[0, 0x305, 1, -1, 0]]);
        let ab = json!([[0, 0x305, 1, -1, 0], [1, 0x305, 4, -1, 0]]);
        assert_eq!(page_json(&first_page)["lines"][0]["runs"], a);
        assert_eq!(timeline(&first_view)["segments"][0]["events"][1]["runs"], a);
        assert_eq!(page_json(&second_page)["lines"][1]["runs"], ab);
        assert_eq!(
            timeline(&second_view)["segments"][0]["events"][3]["runs"],
            ab
        );
        assert_eq!(
            page_json(&store.page(0, 3, 1))["lines"][0]["runs"],
            json!([[0, 0x305, 2, -1, 0]])
        );
    }

    #[test]
    fn literal_styles_and_large_offsets_survive_palette_saturation_and_gaps() {
        let mut store = Store::new(1 << 20);
        store.record(Snapshot(500, 25), "s");
        let mut runs: Vec<_> = (0..300)
            .map(|i| color_run(i, 0x01000000 + i as i32))
            .collect();
        runs.push(color_run(65536, 0x01000000));
        let text = "x".repeat(65537);
        store.record_styled(Line(false), &text, &runs);
        store.record(Delta(500, 25), "");
        let expected: Vec<_> = runs
            .iter()
            .map(|r| json!([r.offset, 0x305, r.style.fg, -1, 0]))
            .collect();
        let page = page_json(&store.page(0, 1, 1));
        assert_eq!(page["lines"][0]["runs"], json!(expected));
        assert_eq!(
            timeline(&store.view(None))["segments"][0]["events"][1]["runs"],
            json!(expected)
        );

        store.record(Snapshot(500, 25), "pending");
        store.record_styled(Line(false), "lost", &[color_run(0, 8)]);
        store.gap();
        store.record(Snapshot(500, 25), "recovered");
        store.record_styled(Line(false), "ok", &[color_run(0, 9), color_run(1, 8)]);
        store.record(Delta(500, 25), "");
        assert_eq!(
            page_json(&store.page(1, 2, 1))["lines"][0]["runs"],
            json!([[0, 0x305, 9, -1, 0], [1, 0x305, 8, -1, 0]])
        );
    }

    #[test]
    fn dense_repeated_styles_fit_the_budget_but_pages_limit_expanded_data() {
        let mut store = Store::new(64 << 10);
        store.record(Snapshot(500, 25), "s");
        let text = "x".repeat(500);
        let runs: Vec<_> = (0..500).map(|i| color_run(i, (i % 2) as i32)).collect();
        for _ in 0..2 {
            store.record(Snapshot(500, 25), "checkpoint");
            for _ in 0..10 {
                store.record_styled(Line(false), &text, &runs);
            }
            store.record(Delta(500, 25), "");
        }
        assert_eq!(store.boundary().oldest_line_id, 0);
        assert!(store.stats.stored_bytes <= store.stats.budget_bytes);
        let page = page_json(&store.page(0, 20, 128));
        assert_eq!(page["lines"][0]["line_id"], 8);
        assert_eq!(page["lines"][11]["line_id"], 19);
        assert_eq!(
            page["lines"][11]["runs"][499],
            json!([499, 0x305, 1, -1, 0])
        );
    }

    #[test]
    fn clear_commits_with_its_frame_and_keeps_only_later_rows_navigable() {
        let mut store = Store::new(1 << 20);
        store.record(Snapshot(80, 25), "screen");
        store.record(Line(false), "old");
        store.record(Delta(80, 25), "");
        let prior = store.boundary();
        store.record(Line(false), "before");
        store.clear_scrollback();
        store.record(Line(false), "after");
        assert_eq!(store.boundary(), prior);
        store.record(Delta(80, 25), "");
        assert!(store.page(0, 1, 128).lines.is_empty());
        assert_eq!(
            page_json(&store.page(0, 3, 128))["lines"],
            json!([
                {"line_id":2,"text":"after","wrapped":false}
            ])
        );
        store.clear_scrollback();
        store.record(Delta(80, 25), "");
        assert!(store.page(0, 3, 128).lines.is_empty());
        assert_eq!(store.stats.gaps, 0);
        assert_eq!(plain(&store.view(None)), "old\nbefore\nafter\n");
    }

    #[test]
    fn pages_publish_only_committed_rows_and_preserve_wraps() {
        let mut store = Store::new(1 << 20);
        assert_eq!(store.boundary(), Boundary::default());
        store.record(Snapshot(80, 25), "screen");
        let initial = store.boundary();
        assert_eq!(initial.sequence, 1);
        store.record(Snapshot(80, 25), "private");
        store.record(Delta(80, 25), "");
        store.record(Line(true), "界 ");
        store.record(Resize(100, 20), "");
        store.record(Line(false), "");
        store.record(Line(false), "\"\\\n ");
        assert_eq!(store.boundary(), initial);
        assert!(store.page(0, 3, 3).lines.is_empty());

        store.record(Delta(100, 20), "");
        let committed = store.boundary();
        assert_eq!(
            page_json(&store.page(0, 3, 3)),
            json!({
                "session_id": "0123456789abcdef0123456789abcdef",
                "generation": 0, "sequence": 2, "oldest_line_id": 0, "next_line_id": 3,
                "lines": [
                    {"line_id": 0, "text": "界 ", "wrapped": true},
                    {"line_id": 1, "text": "", "wrapped": false},
                    {"line_id": 2, "text": "\"\\\n ", "wrapped": false}
                ]
            })
        );
        assert_eq!(store.boundary(), committed);
    }

    #[test]
    fn backward_pages_skip_screen_only_segments_and_stop_at_gaps() {
        let mut store = Store::new(1 << 20);
        store.record(Snapshot(80, 25), "s");
        store.record(Line(false), "a");
        store.record(Line(true), "b");
        store.record(Delta(80, 25), "");
        for _ in 0..3 {
            store.record(Snapshot(80, 25), "s");
            store.record(Delta(80, 25), "d");
        }
        store.record(Snapshot(80, 25), "s");
        store.record(Line(false), "c");
        store.record(Line(false), "d");
        store.record(Delta(80, 25), "");
        let earlier = store.page(0, 3, 2);
        store.record(Line(false), "discarded");
        store.gap();
        assert_eq!(
            store.boundary(),
            Boundary {
                sequence: 6,
                generation: 1,
                oldest_line_id: 4,
                next_line_id: 4,
            }
        );
        store.record(Snapshot(80, 25), "recovered");
        store.record(Line(false), "new");
        store.record(Delta(80, 25), "");
        for (generation, before) in [(0, 5), (1, 4), (1, 6), (1, 0)] {
            let page = store.page(generation, before, 128);
            assert!(page.lines.is_empty());
            assert_eq!(page.boundary, store.boundary());
        }
        assert_eq!(
            page_json(&store.page(1, 5, 128))["lines"],
            json!([{"line_id": 4, "text": "new", "wrapped": false}])
        );
        assert_eq!(
            page_json(&earlier)["lines"],
            json!([
                {"line_id": 1, "text": "b", "wrapped": true},
                {"line_id": 2, "text": "c", "wrapped": false}
            ])
        );
    }

    #[test]
    fn page_limits_take_a_suffix_and_allow_one_oversized_row() {
        let mut store = Store::new(1 << 20);
        store.record(Snapshot(80, 25), "s");
        let large = "x".repeat(MAX_PAGE_TEXT + 1);
        store.record(Line(false), &large);
        store.record(Line(true), "older");
        store.record(Line(false), &large[..MAX_PAGE_TEXT]);
        for _ in 0..129 {
            store.record(Line(false), "");
        }
        store.record(Delta(80, 25), "");
        let newest = page_json(&store.page(0, 132, usize::MAX));
        assert_eq!(newest["lines"][0]["line_id"], 4);
        assert_eq!(newest["lines"][127]["line_id"], 131);
        let limited = page_json(&store.page(0, 4, 4));
        assert_eq!(limited["lines"][0]["line_id"], 2);
        assert_eq!(limited["lines"][1]["line_id"], 3);
        assert_eq!(page_json(&store.page(0, 1, 1))["lines"][0]["text"], large);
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
        let page = store.page(0, 1, 1);
        assert!(old.stats.pending_bytes > large.len());
        assert_eq!(old.stats.evicted_segments, 0);

        store.record(Delta(80, 25), "");
        let current = store.view(None);
        assert_eq!(plain(&old), "old\n");
        assert_eq!(plain(&current), "new\n");
        assert_eq!(page_json(&page)["lines"][0]["text"], "old");
        assert!(store.page(0, 1, 1).lines.is_empty());
        let latest = page_json(&store.page(0, 2, 128));
        assert_eq!(latest["oldest_line_id"], 1);
        assert_eq!(
            latest["lines"],
            json!([{"line_id": 1, "text": "new", "wrapped": false}])
        );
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
        let last_two = store.segments.iter().skip(1).map(|s| s.segment.bytes).sum();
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
