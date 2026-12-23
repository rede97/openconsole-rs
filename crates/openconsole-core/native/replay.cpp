#include "host/precomp.h"
#include "host/inputBuffer.hpp"
#include "interactivity/inc/ServiceLocator.hpp"
#include "types/inc/utils.hpp"
#include "session.h"
#include <bit>
#include <til/hash.h>

// Matches StyleRun in events.rs. Use UTF-8 offsets rather than cell indices:
// clients can have a different Unicode width table than the native buffer.
struct HistoryRun
{
    uint32_t offset;
    uint32_t flags;
    int32_t fg;
    int32_t bg;
    int32_t underline;
};
static_assert(sizeof(HistoryRun) == 20);

extern "C" void rc_history_line(const char* data, size_t len, bool wrapped, const HistoryRun* runs, size_t count) noexcept;
extern "C" void rc_history_resize(int cols, int rows) noexcept;
extern "C" bool rc_history_checkpoint() noexcept;
extern "C" void rc_history_frame(const char* data, size_t len, int cols, int rows, bool snapshot) noexcept;
extern "C" void rc_history_gap() noexcept;
extern "C" void rc_clear_scrollback() noexcept;

// Matches Frame in events.rs. Never retain a pointer into the native buffer.
struct DisplayFrame
{
    uint16_t cols;
    uint16_t rows;
    uint16_t x;
    uint16_t y;
    uint8_t cursor;
    uint32_t modes;
    reconsole::Activity activity;
    uint8_t percent;

    bool operator==(const DisplayFrame&) const = default;
};
static_assert(sizeof(DisplayFrame) == 20);

extern "C" void rc_display_line(int index, const char* data, size_t len, bool wrapped, const HistoryRun* runs, size_t count) noexcept;
extern "C" void rc_present(const DisplayFrame* frame) noexcept;

namespace
{
    // Native console writes can put literal controls in cells. They must never
    // become instructions when replayed. Convert whole UTF-16 runs, not cells.
    void append_text(std::string& out, std::wstring_view text)
    {
        while (!text.empty())
        {
            auto src = text.data();
            auto count = static_cast<int>(Microsoft::Console::Utils::FindActionableControlCharacter(src, text.size()) - src);
            wchar_t replacement;
            if (!count)
            {
                replacement = Microsoft::Console::VirtualTerminal::VtIo::SanitizeUCS2(*src);
                src = &replacement;
                count = 1;
            }

            // A row has 16-bit character offsets; three bytes per code unit suffice.
            const auto start = out.size();
            out.resize(start + count * 3);
            const auto written = WideCharToMultiByte(CP_UTF8, 0, src, count, out.data() + start, count * 3, nullptr, nullptr);
            THROW_LAST_ERROR_IF(!written);
            out.resize(start + written);
            text.remove_prefix(count);
        }
    }

    void append_color(std::string& out, int channel, TextColor color)
    {
        const auto dst = std::back_inserter(out);
        if (color.IsRgb())
        {
            if (channel == 58)
                fmt::format_to(dst, FMT_COMPILE(";58:2::{}:{}:{}"), color.GetR(), color.GetG(), color.GetB());
            else
                fmt::format_to(dst, FMT_COMPILE(";{};2;{};{};{}"), channel, color.GetR(), color.GetG(), color.GetB());
        }
        else if (!color.IsDefault())
        {
            const auto index = color.GetIndex();
            if (channel == 58)
                fmt::format_to(dst, FMT_COMPILE(";58:5:{}"), index);
            else if (color.IsIndex16())
                fmt::format_to(dst, FMT_COMPILE(";{}"), channel - 8 + (index & 7) + (index >= 8 ? 60 : 0));
            else
                fmt::format_to(dst, FMT_COMPILE(";{};5;{}"), channel, index);
        }
    }

    int32_t history_color(TextColor color) noexcept
    {
        if (color.IsDefault()) return -1;
        if (!color.IsRgb()) return color.GetIndex();
        return 0x01000000 | (color.GetR() << 16) | (color.GetG() << 8) | color.GetB();
    }

    uint32_t history_flags(const TextAttribute& attr) noexcept
    {
        return (attr.IsIntense() ? 1u : 0u) |
               (attr.IsFaint() ? 2u : 0u) |
               (attr.IsItalic() ? 4u : 0u) |
               (attr.IsBlinking() ? 8u : 0u) |
               (attr.IsReverseVideo() ? 16u : 0u) |
               (attr.IsInvisible() ? 32u : 0u) |
               (attr.IsCrossedOut() ? 64u : 0u) |
               (attr.IsOverlined() ? 128u : 0u) |
               (static_cast<uint32_t>(attr.GetUnderlineStyle()) << 8);
    }

    // VtIo::FormatAttributes handles only the legacy console subset.
    void set_style(std::string& out, TextAttribute& current, const TextAttribute& next)
    {
        if (current == next)
            return;

        out += "\x1b[0";
        if (next.IsIntense()) out += ";1";
        if (next.IsFaint()) out += ";2";
        if (next.IsItalic()) out += ";3";
        if (next.IsBlinking()) out += ";5";
        if (next.IsReverseVideo()) out += ";7";
        if (next.IsInvisible()) out += ";8";
        if (next.IsCrossedOut()) out += ";9";
        if (next.IsOverlined()) out += ";53";
        if (const auto style = next.GetUnderlineStyle(); style == UnderlineStyle::SinglyUnderlined)
            out += ";4";
        else if (style != UnderlineStyle::NoUnderline)
            fmt::format_to(std::back_inserter(out), FMT_COMPILE(";4:{}"), static_cast<int>(style));
        append_color(out, 38, next.GetForeground());
        append_color(out, 48, next.GetBackground());
        append_color(out, 58, next.GetUnderlineColor());
        out += 'm';
        if (current.IsProtected() != next.IsProtected())
            out += next.IsProtected() ? "\x1b[1\"q" : "\x1b[0\"q";
        current = next;
    }

    // A rotation moves the dirty bits and the previous row fingerprints with
    // the text, even when many lines scroll within one console write.
    struct Changes
    {
        struct Row
        {
            size_t fingerprint = 0;
            bool dirty = false;
        };

        std::vector<Row> rows;
        size_t first = 0;
        int scrolled = 0;
        bool touched = false;

        Row& at(int index) noexcept
        {
            return rows[(first + index) % rows.size()];
        }

        bool update(const TextBuffer& buffer, int top, bool reset)
        {
            auto changed = scrolled != 0;
            if (reset || touched || changed)
            {
                const auto height = static_cast<int>(rows.size());
                for (auto i = 0; i < height; ++i)
                {
                    auto& entry = at(i);
                    const auto exposed = i >= height - scrolled;
                    if (!reset && !exposed && !entry.dirty)
                        continue;

                    // Mutable access alone need not change the display (e.g.
                    // setting a wrap flag, or rewriting identical TUI cells).
                    const auto& row = buffer.GetRowByOffset(top + i);
                    til::hasher hash;
                    hash.write(row.GetLineRendition()).write(row.GetText());
                    if (reconsole::local)
                        hash.write(row.WasWrapForced()).write(row.WasDoubleBytePadded());
                    for (const auto& run : row.Attributes().runs())
                    {
                        hash.write(run.length).write(static_cast<const void*>(&run.value), sizeof(run.value));
                    }
                    entry.dirty = !reset && (exposed || entry.fingerprint != hash.finalize());
                    entry.fingerprint = hash.finalize();
                    changed |= entry.dirty;
                }
                touched = false;
            }
            return changed;
        }
    };

    struct CursorState
    {
        til::point position;
        TextAttribute attributes;
        CursorType type;
        bool wrap;
        bool delayed;
        bool blinking;
        bool visible;

        bool operator==(const CursorState&) const = default;
    };

    CursorState cursor_state(const SCREEN_INFORMATION& screen)
    {
        const auto& cursor = screen.GetTextBuffer().GetCursor();
        const auto pos = cursor.GetPosition();
        return { pos, screen.GetAttributes(), cursor.GetType(), WI_IsFlagSet(screen.OutputMode, ENABLE_WRAP_AT_EOL_OUTPUT),
                 cursor.GetDelayEOLWrap() == pos, cursor.IsBlinking(), cursor.IsVisible() };
    }

    // A native attribute change can bisect a wide glyph. Use the leading
    // cell's style and emit the entire cluster exactly once.
    void visit_runs(const ROW& row, til::CoordType limit, auto&& visit)
    {
        til::CoordType x = 0;
        til::CoordType boundary = 0;
        for (const auto& run : row.Attributes().runs())
        {
            if (x >= limit) break;
            boundary += run.length;
            const auto end = std::min(limit, row.AdjustToGlyphEnd(boundary));
            if (x < end)
            {
                visit(run.value, x, end);
                x = end;
            }
        }
    }

    void append_page(std::string& out, const SCREEN_INFORMATION& screen, const TextBuffer& buffer, til::size size, Changes* patch = nullptr)
    {
        // DECSET 1049 saves the cursor before entering the alternate page.
        // The host restores those coordinates, not the reflowed text offset.
        const auto cursor = cursor_state(screen);
        const auto pos = cursor.position;
        const auto page = &buffer == &screen.GetTextBuffer() ? screen.GetVtPageArea() : buffer.GetSize();
        const auto top = std::clamp(pos.y - size.height + 1, page.Top(), std::max(page.Top(), page.BottomExclusive() - size.height));
        const auto bottom = std::min(page.BottomExclusive(), top + size.height);
        const auto pending = cursor.wrap && cursor.delayed && pos.x + 1 == size.width && pos.y >= top && pos.y < bottom;

        out += "\x1b[?25l\x1b[?7l\x1b[0m\x1b[0\"q";
        if (!patch)
            out += "\x1b[H\x1b[2J";
        else if (patch->scrolled)
            fmt::format_to(std::back_inserter(out), FMT_COMPILE("\x1b[{}S"), patch->scrolled);
        TextAttribute current;
        const auto paint = [&](til::CoordType y) {
            const auto& row = buffer.GetRowByOffset(y);
            const auto rendition = row.GetLineRendition();
            const auto& runs = row.Attributes().runs();
            auto limit = std::min(row.GetReadableColumnCount(), rendition == LineRendition::SingleWidth ? size.width : size.width / 2);
            if (!(pending && y == pos.y) && runs.back().value == TextAttribute{})
            {
                const auto blankStart = row.size() - runs.back().length;
                limit = std::min(limit, std::max(blankStart, row.GetLastNonSpaceColumn()));
            }
            const auto replace = patch && y < bottom - patch->scrolled;
            if (!replace && limit == 0 && rendition == LineRendition::SingleWidth)
                return;

            fmt::format_to(std::back_inserter(out), FMT_COMPILE("\x1b[{};1H"), y - top + 1);
            if (replace)
            {
                // Erase the old tail in default colors and undo any previous
                // double-width rendition before painting the replacement.
                set_style(out, current, {});
                out += "\x1b#5\x1b[2K";
            }
            if (rendition == LineRendition::DoubleWidth) out += "\x1b#6";
            if (rendition == LineRendition::DoubleHeightTop) out += "\x1b#3";
            if (rendition == LineRendition::DoubleHeightBottom) out += "\x1b#4";
            visit_runs(row, limit, [&](const TextAttribute& attr, auto x, auto end) {
                set_style(out, current, attr);
                append_text(out, row.GetText(x, end));
            });
        };
        for (auto y = top; y < bottom; ++y)
        {
            if (patch && !std::exchange(patch->at(y - top).dirty, false)) continue;
            if (!pending || y != pos.y) paint(y);
        }

        if (cursor.wrap) out += "\x1b[?7h";
        if (pending)
            paint(pos.y); // A CUP after this would cancel the pending wrap.
        else
            fmt::format_to(std::back_inserter(out), FMT_COMPILE("\x1b[{};{}H"), std::clamp(pos.y - top + 1, 1, size.height), std::clamp(pos.x + 1, 1, size.width));
        set_style(out, current, cursor.attributes);
        const auto type = cursor.type;
        const auto shape = type == CursorType::FullBox ? 1 : type == CursorType::Underscore ? 3 : type == CursorType::VerticalBar ? 5 : 0;
        fmt::format_to(std::back_inserter(out), FMT_COMPILE("\x1b[{} q"), shape && !cursor.blinking ? shape + 1 : shape);
        if (!shape && !cursor.blinking) out += "\x1b[?12l";
        if (cursor.visible) out += "\x1b[?25h";
    }

    bool win32_mouse(const CONSOLE_INFORMATION& console)
    {
        const auto input = console.GetActiveInputBuffer();
        return !input->GetTerminalInput().IsTrackingMouseInput() &&
               WI_IsFlagSet(input->InputMode, ENABLE_MOUSE_INPUT) && WI_IsFlagClear(console.Flags, CONSOLE_QUICK_EDIT_MODE);
    }

    DisplayFrame display_frame(const CONSOLE_INFORMATION& console, const SCREEN_INFORMATION& screen,
                               til::size size, int top, reconsole::Activity activity, uint8_t percent)
    {
        using Mode = Microsoft::Console::VirtualTerminal::TerminalInput::Mode;
        const auto& vt = console.GetActiveInputBuffer()->GetTerminalInput();
        uint32_t modes = 0;
        if (&screen != &screen.GetMainBuffer()) modes |= 1u << 0;
        if (console.GetRenderSettings().GetRenderMode(Microsoft::Console::Render::RenderSettings::Mode::ScreenReversed)) modes |= 1u << 1;
        if (console.GetBracketedPasteMode()) modes |= 1u << 2;
        if (vt.GetInputMode(Mode::CursorKey)) modes |= 1u << 3;
        if (vt.GetInputMode(Mode::Keypad)) modes |= 1u << 4;
        if (vt.GetInputMode(Mode::BackarrowKey)) modes |= 1u << 5;
        if (vt.GetInputMode(Mode::FocusEvent)) modes |= 1u << 6;
        if (win32_mouse(console))
        {
            modes |= (1u << 9) | (1u << 10);
        }
        else
        {
            if (vt.GetInputMode(Mode::DefaultMouseTracking)) modes |= 1u << 7;
            if (vt.GetInputMode(Mode::ButtonEventMouseTracking)) modes |= 1u << 8;
            if (vt.GetInputMode(Mode::AnyEventMouseTracking)) modes |= 1u << 9;
            if (vt.GetInputMode(Mode::SgrMouseEncoding)) modes |= 1u << 10;
            if (vt.GetInputMode(Mode::Utf8MouseEncoding)) modes |= 1u << 11;
        }
        if (vt.GetInputMode(Mode::AlternateScroll)) modes |= 1u << 12;

        const auto& cursor = screen.GetTextBuffer().GetCursor();
        const auto pos = cursor.GetPosition();
        const auto type = cursor.GetType();
        const auto visible = cursor.IsVisible() && pos.y >= top && pos.y < top + size.height;
        const auto shape = !visible ? 0 : type == CursorType::VerticalBar ? 3 :
                           (type == CursorType::Underscore || type == CursorType::DoubleUnderscore) ? 2 : 1;
        return { static_cast<uint16_t>(size.width), static_cast<uint16_t>(size.height),
                 static_cast<uint16_t>(std::clamp(pos.x, 0, size.width - 1)),
                 static_cast<uint16_t>(std::clamp(pos.y - top, 0, size.height - 1)),
                 static_cast<uint8_t>(shape), modes, activity, percent };
    }

    void append_modes(std::string& out, const CONSOLE_INFORMATION& console)
    {
        using Mode = Microsoft::Console::VirtualTerminal::TerminalInput::Mode;
        const auto input = console.GetActiveInputBuffer();
        const auto& vt = input->GetTerminalInput();
        if (console.GetRenderSettings().GetRenderMode(Microsoft::Console::Render::RenderSettings::Mode::ScreenReversed)) out += "\x1b[?5h";
        if (console.GetBracketedPasteMode()) out += "\x1b[?2004h";
        if (vt.GetInputMode(Mode::CursorKey)) out += "\x1b[?1h";
        if (vt.GetInputMode(Mode::Keypad)) out += "\x1b=";
        if (vt.GetInputMode(Mode::BackarrowKey)) out += "\x1b[?67h";
        if (vt.GetInputMode(Mode::LineFeed)) out += "\x1b[20h";
        if (!vt.GetInputMode(Mode::AutoRepeat)) out += "\x1b[?8l";
        if (vt.GetInputMode(Mode::FocusEvent)) out += "\x1b[?1004h";
        out += vt.GetInputMode(Mode::AlternateScroll) ? "\x1b[?1007h" : "\x1b[?1007l";
        if (win32_mouse(console))
        {
            // SetConsoleMode enables SGR all-motion independently of DECSET.
            out += "\x1b[?1003;1006h";
        }
        else
        {
            if (vt.GetInputMode(Mode::DefaultMouseTracking)) out += "\x1b[?1000h";
            if (vt.GetInputMode(Mode::ButtonEventMouseTracking)) out += "\x1b[?1002h";
            if (vt.GetInputMode(Mode::AnyEventMouseTracking)) out += "\x1b[?1003h";
            if (vt.GetInputMode(Mode::Utf8MouseEncoding)) out += "\x1b[?1005h";
            if (vt.GetInputMode(Mode::SgrMouseEncoding)) out += "\x1b[?1006h";
        }
    }
}

// Borrow the captured UTF-8 until Rust finishes writing it, without retaining
// a reference to the console or making a second copy for the pipe.
struct ScreenSnapshot
{
    int cols;
    int rows;
    int x;
    int y;
    bool visible;
    bool alternate;
    const char* data;
    size_t len;
    std::string* storage;
};

extern "C" HRESULT rc_capture(ScreenSnapshot* result) noexcept
try
{
    auto storage = std::make_unique<std::string>();
    auto& text = *storage;
    auto& console = Microsoft::Console::Interactivity::ServiceLocator::LocateGlobals().getConsoleInformation();
    // This is a pure read: don't run the global UnlockConsole commit hook,
    // which publishes pending attachments and records history.
    console.LockConsole();
    const auto unlock = wil::scope_exit([&] { console.UnlockConsole(); });
    RETURN_HR_IF(E_PENDING, WI_IsFlagClear(console.Flags, CONSOLE_INITIALIZED) || !console.HasActiveOutputBuffer());
    const auto& screen = console.GetActiveOutputBuffer();
    const auto& buffer = screen.GetTextBuffer();
    const auto page = screen.GetVtPageArea();
    const auto size = page.Dimensions();
    for (auto y = page.Top(); y < page.BottomExclusive(); ++y)
    {
        const auto& row = buffer.GetRowByOffset(y);
        visit_runs(row, row.GetLastNonSpaceColumn(), [&](const TextAttribute& attr, auto x, auto end) {
            if (attr.IsInvisible())
                text.append(end - x, ' ');
            else
                append_text(text, row.GetText(x, end));
        });
        // Concealment or sanitizing NUL cells can leave additional padding.
        while (!text.empty() && text.back() == ' ') text.pop_back();
        text += '\n';
    }
    const auto& cursor = buffer.GetCursor();
    const auto pos = cursor.GetPosition();
    *result = { size.width, size.height, pos.x, pos.y - page.Top(), cursor.IsVisible(), &screen != &screen.GetMainBuffer(),
                text.data(), text.size(), storage.release() };
    return S_OK;
}
CATCH_RETURN()

extern "C" void rc_release_capture(std::string* storage) noexcept
{
    delete storage;
}

// Called under LockConsole. No VtIo writer: the reset is for the new peer only.
std::string reconsole_snapshot()
{
    auto& console = Microsoft::Console::Interactivity::ServiceLocator::LocateGlobals().getConsoleInformation();
    auto& main = console.GetActiveOutputBuffer().GetMainBuffer();
    const auto size = main.GetActiveBuffer().GetVtPageArea().Dimensions();
    const auto alt = main.GetAltBuffer();
    const auto oldSize = main.GetBufferSize().Dimensions();
    std::string out = "\x1b" "c";
    if (alt && oldSize != size && console.GetWrapText())
    {
        // ConPTY defers resizing the hidden main buffer until 1049l. Project
        // the same reflow for this snapshot only: clipping the old lines
        // would lose their right halves when a narrower client exits the TUI.
        TextBuffer projected{ size, TextAttribute{}, 0, false, nullptr };
        if (oldSize.width != size.width && oldSize.height > size.height)
        {
            // _handleDeferredResize changes the width before shrinking height.
            TextBuffer intermediate{ { size.width, oldSize.height }, TextAttribute{}, 0, false, nullptr };
            TextBuffer::Reflow(main.GetTextBuffer(), intermediate);
            TextBuffer::Reflow(intermediate, projected);
        }
        else
        {
            TextBuffer::Reflow(main.GetTextBuffer(), projected);
        }
        append_page(out, main, projected, size);
    }
    else
    {
        append_page(out, main, main.GetTextBuffer(), size);
    }
    if (alt)
    {
        out += "\x1b[?1049h";
        append_page(out, *alt, alt->GetTextBuffer(), size);
    }
    append_modes(out, console);
    return out;
}

namespace
{
    // LockConsole serializes mutation hooks and the outermost commit. Never
    // keep a second copy of the grid, or dereference a previous buffer.
    struct History
    {
        const TextBuffer* buffer = nullptr;
        uint64_t generation = 0;
        til::size grid{};
        int top = 0;
        Changes changes;
        CursorState cursor{};
        DisplayFrame frame{};
        std::string modes;
        std::string nextModes;
        std::string line;
        std::vector<HistoryRun> runs;
    };

    History history;

    // A single one-shot timer coalesces bursts, including the last write
    // before an application goes idle. All deadlines belong to LockConsole.
    wil::unique_threadpool_timer displayTimer;
    uint64_t nextFrame = 0;
    uint64_t previewDue = 0;
    uint64_t scheduled = 0;

    void CALLBACK display_tick(PTP_CALLBACK_INSTANCE, void*, PTP_TIMER) noexcept
    {
        auto& console = Microsoft::Console::Interactivity::ServiceLocator::LocateGlobals().getConsoleInformation();
        console.LockConsole();
        // Use the raw unlock, not the outermost commit hook a second time.
        const auto unlock = wil::scope_exit([&] { console.UnlockConsole(); });
        if (std::exchange(scheduled, 0))
            reconsole::commit();
    }

    bool defer_display(bool incomplete) noexcept
    {
        const auto now = GetTickCount64();
        // A stalled parser or unmatched DECSET 2026 must not freeze the
        // window forever. A preview reads committed cells, not parser input.
        if (!incomplete)
            previewDue = 0;
        else if (!previewDue)
            previewDue = now + 1000;
        const auto due = std::max(nextFrame, previewDue);
        if (now >= due)
        {
            previewDue = 0;
            scheduled = 0;
            return false;
        }
        // A completed update can bring an outstanding timeout forward.
        if (!scheduled || due < scheduled)
        {
            scheduled = due;
            auto delay = std::bit_cast<FILETIME>(-static_cast<int64_t>(due - now) * 10000);
            SetThreadpoolTimer(displayTimer.get(), &delay, 0, 0);
        }
        return true;
    }

    void gap() noexcept
    {
        history.buffer = nullptr;
        if (!reconsole::local)
            rc_history_gap();
    }

    // Negative indices denote lines leaving the main page for scrollback.
    void capture_line(const ROW& row, int index = -1)
    {
        auto& text = history.line;
        auto& runs = history.runs;
        text.clear();
        runs.clear();

        // Preserve painted spaces, but not the unpainted remainder of a wide
        // console row. MeasureRight already excludes wide-character padding.
        const auto wrapped = row.WasWrapForced();
        auto limit = row.MeasureRight();
        if (!wrapped && limit < row.GetReadableColumnCount())
        {
            til::CoordType end = 0;
            for (const auto& run : row.Attributes().runs())
            {
                end += run.length;
                const auto& a = run.value;
                if (end > limit && (!a.GetBackground().IsDefault() || a.IsReverseVideo() ||
                                    a.GetUnderlineStyle() != UnderlineStyle::NoUnderline || a.IsCrossedOut() || a.IsOverlined()))
                {
                    limit = end;
                }
            }
        }
        HistoryRun current{ 0, 0, -1, -1, -1 };
        visit_runs(row, std::min(limit, row.GetReadableColumnCount()), [&](const TextAttribute& attr, auto x, auto end) {
            const HistoryRun next{ static_cast<uint32_t>(text.size()), history_flags(attr),
                                   history_color(attr.GetForeground()), history_color(attr.GetBackground()),
                                   history_color(attr.GetUnderlineColor()) };
            if (next.flags != current.flags || next.fg != current.fg || next.bg != current.bg || next.underline != current.underline)
            {
                runs.push_back(next);
                current = next;
            }
            // Older clients only understand plain text. Never disclose a
            // concealed glyph to them, to JSON consumers or through copying.
            if (attr.IsInvisible())
                text.append(static_cast<size_t>(end - x), ' ');
            else
                append_text(text, row.GetText(x, end));
        });
        if (reconsole::local)
            rc_display_line(index, text.data(), text.size(), wrapped, runs.data(), runs.size());
        else
            rc_history_line(text.data(), text.size(), wrapped, runs.data(), runs.size());
    }

    void scroll(const TextBuffer& buffer, int count) noexcept
    try
    {
        if (!buffer.IsActiveBuffer())
            return;
        const auto& console = Microsoft::Console::Interactivity::ServiceLocator::LocateGlobals().getConsoleInformation();
        if (WI_IsFlagClear(console.Flags, CONSOLE_INITIALIZED) || !console.HasActiveOutputBuffer())
            return;
        const auto& screen = console.GetActiveOutputBuffer();
        if (&screen.GetTextBuffer() != &buffer)
            return;

        if (history.buffer == &buffer)
        {
            auto& changes = history.changes;
            changes.first = (changes.first + count) % changes.rows.size();
            changes.scrolled = std::min(changes.scrolled + count, static_cast<int>(changes.rows.size()));
        }
        else
        {
            // A switch in the middle of an update also requires a frame if
            // the application switches back before the next safe point.
            history.buffer = nullptr;
        }

        if (&screen != &screen.GetMainBuffer())
            return;
        for (auto y = 0; y < count; ++y)
        {
            capture_line(buffer.GetRowByOffset(y));
        }
    }
    catch (...)
    {
        gap();
    }
}

void reconsole::initializeDisplay()
{
    displayTimer.reset(THROW_LAST_ERROR_IF_NULL(CreateThreadpoolTimer(display_tick, nullptr, nullptr)));
}

void reconsole::dirty(const TextBuffer& buffer, int row) noexcept
{
    // Reflow (including attach's hidden main-page projection) populates
    // temporary buffers through this same hook. Only track the published one.
    if (history.buffer == &buffer && row >= history.top && row - history.top < history.grid.height)
    {
        history.changes.at(row - history.top).dirty = true;
        history.changes.touched = true;
    }
}

void reconsole::clearScrollback(const TextBuffer& buffer) noexcept
{
    const auto& console = Microsoft::Console::Interactivity::ServiceLocator::LocateGlobals().getConsoleInformation();
    if (!console.HasActiveOutputBuffer())
        return;
    const auto& screen = console.GetActiveOutputBuffer();
    if (&screen != &screen.GetMainBuffer() || &buffer != &screen.GetTextBuffer())
        return;

    // ED 3 changes no visible cells. Force the next safe point to publish
    // even if the cursor, grid and every row fingerprint are unchanged.
    history.buffer = nullptr;
    rc_clear_scrollback();
}

void reconsole::scrolling(const TextBuffer& buffer) noexcept
{
    scroll(buffer, 1);
}

void reconsole::scrollRows(const TextBuffer& buffer, int firstRow, int size, int delta) noexcept
{
    // Only a full-height upward move loses rows to scrollback. A margin
    // scroll, insert or other rectangle copy just dirties its destinations.
    if (delta < 0 && firstRow + delta == 0 && firstRow + size == buffer.TotalRowCount() && size > 0)
        scroll(buffer, firstRow);
}

void reconsole::record(Activity activity, uint8_t percent, bool closing) noexcept
try
{
    const auto& console = Microsoft::Console::Interactivity::ServiceLocator::LocateGlobals().getConsoleInformation();
    if (WI_IsFlagClear(console.Flags, CONSOLE_INITIALIZED) || !console.HasActiveOutputBuffer() ||
        !console.GetActiveInputBuffer() || !atGround)
        return;
    const auto& screen = console.GetActiveOutputBuffer();
    const auto page = screen.GetVtPageArea();
    const auto size = page.Dimensions();
    if (size.width <= 0 || size.height <= 0)
        return;
    if (history.grid != size)
    {
        // Keep distinct committed resizes in order even while a frame is
        // synchronized or the VT parser is waiting for a suffix.
        if (!local && history.grid.height)
            rc_history_resize(size.width, size.height);
        history.grid = size;
        history.buffer = nullptr;
    }
    const auto incomplete = !atGround(screen.GetStateMachine()) || console.GetRenderSettings().GetRenderMode(
        Microsoft::Console::Render::RenderSettings::Mode::SynchronizedOutput);
    if (local ? (!closing && defer_display(incomplete)) : incomplete)
        return;

    const auto& buffer = screen.GetTextBuffer();
    // TextBuffer seeds each instance's mutation counter 2^32 apart. This
    // detects even a replacement alt page allocated at the same address.
    const auto generation = buffer.GetLastMutationId() >> 32;
    const auto checkpoint = !local && rc_history_checkpoint();
    const auto reset = checkpoint || history.buffer != &buffer || history.generation != generation || history.top != page.Top();
    auto& changes = history.changes;
    if (reset)
    {
        changes.rows.resize(size.height);
        changes.first = 0;
        changes.scrolled = 0;
    }
    const auto changed = changes.update(buffer, page.Top(), reset);
    history.buffer = &buffer;
    history.generation = generation;
    history.top = page.Top();
    if (local)
    {
        const auto frame = display_frame(console, screen, size, page.Top(), activity, percent);
        if (!reset && !changed && frame == history.frame)
            return;

        for (auto i = 0; i < size.height; ++i)
        {
            capture_line(buffer.GetRowByOffset(page.Top() + i), i);
            changes.at(i).dirty = false;
        }
        changes.scrolled = 0;
        history.frame = frame;
        rc_present(&frame);
        nextFrame = GetTickCount64() + 8;
        return;
    }
    const auto cursor = cursor_state(screen);
    history.nextModes.clear();
    append_modes(history.nextModes, console);
    if (!reset && !changed && cursor == history.cursor && history.modes == history.nextModes)
        return;

    std::string vt;
    if (reset)
    {
        vt = reconsole_snapshot();
    }
    else
    {
        append_page(vt, screen, buffer, size, &changes);
        if (history.modes != history.nextModes)
        {
            // Restore the defaults assumed by append_modes, without RIS
            // (which would also discard both pages).
            vt += "\x1b[?5;2004;1;67;1004;1000;1002;1003;1005;1006l\x1b>\x1b[20l\x1b[?8h";
            vt += history.nextModes;
        }
    }
    history.cursor = cursor;
    history.modes.swap(history.nextModes);
    changes.scrolled = 0;
    rc_history_frame(vt.data(), vt.size(), size.width, size.height, checkpoint);

    // Rotation is decided by the store after charging the completed delta,
    // including any lines or resizes that preceded it in this update.
    if (!checkpoint && rc_history_checkpoint())
    {
        if (!reset)
            vt = reconsole_snapshot();
        rc_history_frame(vt.data(), vt.size(), size.width, size.height, true);
    }
}
catch (...)
{
    gap();
}
