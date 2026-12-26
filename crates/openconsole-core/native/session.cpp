#include "host/precomp.h"
#include "host/handle.h"
#include "host/output.h"
#include "host/outputStream.hpp"
#include "interactivity/inc/ServiceLocator.hpp"
#include "terminal/adapter/InteractDispatch.hpp"
#include "terminal/parser/InputStateMachineEngine.hpp"
#include "session.h"

using namespace Microsoft::Console::VirtualTerminal;
using Microsoft::Console::Interactivity::ServiceLocator;

std::string reconsole_snapshot();
extern "C" bool rc_enqueue(const char* data, size_t size, bool snapshot) noexcept;
extern "C" void rc_drain() noexcept;
extern "C" void rc_abort_stream() noexcept;
extern "C" void rc_history_boundary() noexcept;
extern "C" bool rc_activity(uint8_t kind, uint8_t percent, bool initial) noexcept;

namespace
{
    struct ConsoleLock
    {
        ConsoleLock() { LockConsole(); }
        ~ConsoleLock() { UnlockConsole(); } // also dispatches pending Ctrl events
    };

    // Reset at detach, so a partial UTF-8 or input escape sequence from a
    // disconnected client cannot consume the next client's first keystroke.
    struct Input
    {
        StateMachine parser{ std::make_unique<InputStateMachineEngine>(std::make_unique<InteractDispatch>()) };
        til::u8state decoder;
        std::wstring text;
    };

    enum class Phase
    {
        Detached,
        Pending, // Waiting for a complete update, no live writer yet.
        Preview, // Sent committed cells only; must not forward a VT suffix.
        Live,
        Failed,
    };

    std::unique_ptr<Input> input;
    Phase phase = Phase::Detached;

    // Host state, not connection state. Keep the last percentage through
    // indeterminate progress for a subsequent pause/error without a value.
    reconsole::Activity activity = reconsole::Activity::Idle;
    uint8_t progress = 0;
    enum class Command : uint8_t { Unknown, Running, Succeeded, Failed, Finished };
    Command command = Command::Unknown;
    uint32_t exitCode = 0;

    // All updates and reads take place under the existing console lock.
    // Bucket tags make expiration independent of polling frequency.
    constexpr uint64_t bucketMs = 50;
    struct Bucket
    {
        uint64_t tick;
        uint64_t bytes;
    };
    std::array<Bucket, 1000 / bucketMs> traffic{};
    uint64_t totalBytes = 0;
    uint64_t lastOutput = 0;

    uint8_t reportedProgress() noexcept
    {
        return activity == reconsole::Activity::Indeterminate ? uint8_t{ 0 } : progress;
    }

    bool publishActivity(bool initial) noexcept
    {
        return rc_activity(static_cast<uint8_t>(activity), reportedProgress(), initial);
    }

    // Called under the outermost console lock, never from inside the parser.
    // Queue the snapshot and enable forwarding in the same critical section.
    void publish(bool expired) noexcept
    {
        if (phase != Phase::Pending && phase != Phase::Preview)
        {
            return;
        }

        const auto& console = ServiceLocator::LocateGlobals().getConsoleInformation();
        const auto& screen = console.GetActiveOutputBuffer();
        const auto ground = reconsole::atGround(screen.GetStateMachine());
        if (phase == Phase::Preview)
        {
            if (!ground)
            {
                return;
            }
        }
        else if (!expired && (!ground || console.GetRenderSettings().GetRenderMode(
                     Microsoft::Console::Render::RenderSettings::Mode::SynchronizedOutput)))
        {
            return;
        }

        try
        {
            const auto vt = reconsole_snapshot();
            // A preview is already the first snapshot. Its later resync must
            // not turn a live completion into a second recovered indication.
            if (rc_enqueue(vt.data(), vt.size(), true) &&
                (phase == Phase::Preview || publishActivity(true)))
            {
                phase = ground ? Phase::Live : Phase::Preview;
                return;
            }
        }
        catch (...)
        {
            // A replay failure belongs to the peer, not the writing application.
            rc_abort_stream();
        }
        phase = Phase::Failed;
    }
}

void reconsole::setActivity(Activity kind, uint8_t percent) noexcept
{
    if (kind == Activity::Indeterminate)
    {
        percent = progress;
    }
    else if ((kind == Activity::Error || kind == Activity::Paused) && !percent)
    {
        percent = progress ? progress : uint8_t{ 100 };
    }
    else if (kind == Activity::Idle)
    {
        percent = 0;
    }
    if (kind == activity && percent == progress)
    {
        return;
    }
    activity = kind;
    progress = percent;
    if ((phase == Phase::Live || phase == Phase::Preview) && !publishActivity(false))
    {
        phase = Phase::Failed;
    }
}

void reconsole::resetActivity() noexcept
{
    command = Command::Unknown;
    setActivity(Activity::Idle);
}

void reconsole::commandStarted() noexcept
{
    command = Command::Running;
    if (activity >= Activity::Succeeded)
    {
        setActivity(Activity::Idle);
    }
}

void reconsole::commandFinished(std::optional<unsigned int> code) noexcept
{
    exitCode = code.value_or(0);
    command = !code ? Command::Finished : (exitCode ? Command::Failed : Command::Succeeded);
    setActivity(!code ? Activity::Finished : (exitCode ? Activity::Failed : Activity::Succeeded));
}

void reconsole::recordVt(const std::wstring_view text) noexcept
{
    if (text.empty())
        return;
    // Query encoded length only. Do not create a second VT stream while detached.
    const auto length = WideCharToMultiByte(CP_UTF8, 0, text.data(), gsl::narrow_cast<int>(text.size()), nullptr, 0, nullptr, nullptr);
    if (length <= 0)
        return;
    lastOutput = GetTickCount64();
    const auto tick = lastOutput / bucketMs;
    auto& bucket = traffic[tick % traffic.size()];
    if (bucket.tick != tick)
        bucket = { tick, 0 };
    bucket.bytes += static_cast<uint64_t>(length);
    totalBytes += static_cast<uint64_t>(length);
}

bool reconsole::streaming() noexcept
{
    return phase == Phase::Live;
}

void reconsole::commit() noexcept
{
    if (trackRows)
    {
        record(activity, reportedProgress());
    }
    if (local)
        return;
    publish(false);
    if (trackRows && (phase == Phase::Live || phase == Phase::Preview))
    {
        rc_history_boundary();
    }
}

// The reader waits outside LockConsole. If the application pauses indefinitely
// inside a frame, the attachment may show committed cells, never a raw suffix.
extern "C" void rc_snapshot_timeout() noexcept
{
    const ConsoleLock lock;
    if (phase == Phase::Pending)
    {
        publish(true);
    }
}

void reconsole::output(const std::string_view bytes) noexcept
{
    if (streaming() && !rc_enqueue(bytes.data(), bytes.size(), false))
    {
        phase = Phase::Failed;
    }
}

void reconsole::finish() noexcept
{
    if (local)
    {
        record(activity, reportedProgress(), true);
        return;
    }
    if (input)
    {
        publish(true);
        if (trackRows)
        {
            rc_history_boundary();
        }
        rc_drain();
    }
}

// Matches Status in the Rust core. No text, VT buffer or process enumeration.
struct ConsoleStatus
{
    uint64_t total;
    uint64_t rate;
    uint64_t ageMs;
    int cols;
    int rows;
    uint32_t code;
    reconsole::Activity kind;
    uint8_t percent;
    Command commandState;
};
static_assert(sizeof(ConsoleStatus) == 40);

extern "C" HRESULT rc_status(ConsoleStatus* result) noexcept
try
{
    auto& console = ServiceLocator::LocateGlobals().getConsoleInformation();
    // A status read must not trigger the outermost unlock's commit hook.
    console.LockConsole();
    const auto unlock = wil::scope_exit([&] { console.UnlockConsole(); });
    RETURN_HR_IF(E_PENDING, WI_IsFlagClear(console.Flags, CONSOLE_INITIALIZED) || !console.HasActiveOutputBuffer());
    const auto size = console.GetActiveOutputBuffer().GetViewport().Dimensions();
    const auto now = GetTickCount64();
    const auto tick = now / bucketMs;
    uint64_t rate = 0;
    for (const auto& bucket : traffic)
    {
        if (tick - bucket.tick < traffic.size())
            rate += bucket.bytes;
    }
    *result = { totalBytes, rate, now - lastOutput, size.width, size.height, exitCode, activity, reportedProgress(), command };
    return S_OK;
}
CATCH_RETURN()

// GetConsoleTitleW reads the client process's console. Read the actual
// hosted console instead, including while no interactive seat is attached.
extern "C" HRESULT rc_title(void* out, void (*copy)(void*, const wchar_t*, size_t)) noexcept
try
{
    auto& console = ServiceLocator::LocateGlobals().getConsoleInformation();
    console.LockConsole();
    const auto unlock = wil::scope_exit([&] { console.UnlockConsole(); });
    RETURN_HR_IF(E_PENDING, WI_IsFlagClear(console.Flags, CONSOLE_INITIALIZED));
    const auto title = console.GetTitle();
    if (!title.empty())
    {
        copy(out, title.data(), title.size());
    }
    return S_OK;
}
CATCH_RETURN()

static HRESULT resizeLocked(int cols, int rows)
{
    auto& console = ServiceLocator::LocateGlobals().getConsoleInformation();
    RETURN_HR_IF(E_PENDING, WI_IsFlagClear(console.Flags, CONSOLE_INITIALIZED) || !console.HasActiveOutputBuffer());
    const auto size = console.GetActiveOutputBuffer().GetViewport().Dimensions();
    if (size.width != cols || size.height != rows)
    {
        ConhostInternalGetSet api{ console };
        RETURN_HR_IF(E_INVALIDARG, !api.ResizeWindow(cols, rows));
    }
    return S_OK;
}

extern "C" HRESULT rc_resize(int cols, int rows) noexcept
try
{
    const ConsoleLock lock;
    return resizeLocked(cols, rows);
}
CATCH_RETURN()

extern "C" HRESULT rc_attach(int cols, int rows) noexcept
try
{
    const ConsoleLock lock;
    auto next = std::make_unique<Input>();
    // (0, 0) means no size was requested. The outermost unlock publishes
    // the snapshot only after the new grid and input state are both ready.
    if (cols || rows)
    {
        RETURN_IF_FAILED(resizeLocked(cols, rows));
    }
    input = std::move(next);
    phase = Phase::Pending;
    // Even an idle shell gets a commit at this lock's release.
    return S_OK;
}
CATCH_RETURN()

extern "C" HRESULT rc_input(const char* data, size_t size) noexcept
try
{
    const ConsoleLock lock;
    if (reconsole::local)
    {
        const auto& console = ServiceLocator::LocateGlobals().getConsoleInformation();
        RETURN_HR_IF(E_PENDING, WI_IsFlagClear(console.Flags, CONSOLE_INITIALIZED) ||
                     !console.HasActiveOutputBuffer() || !console.GetActiveInputBuffer());
        if (!input)
            input = std::make_unique<Input>();
    }
    RETURN_HR_IF(E_HANDLE, !input);
    RETURN_IF_FAILED(til::u8u16({ data, size }, input->text, input->decoder));
    if (!input->text.empty())
    {
        input->parser.ProcessString(input->text);
    }
    return S_OK;
}
CATCH_RETURN()

extern "C" void rc_detach() noexcept
{
    const ConsoleLock lock;
    phase = Phase::Detached;
    input.reset();
}

extern "C" void rc_terminate() noexcept
{
    const ConsoleLock lock;
    CloseConsoleProcessState();
}
