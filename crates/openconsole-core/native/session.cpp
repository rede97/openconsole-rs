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

    bool publishActivity(bool initial) noexcept
    {
        const auto value = activity == reconsole::Activity::Indeterminate ? uint8_t{ 0 } : progress;
        return rc_activity(static_cast<uint8_t>(activity), value, initial);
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

void reconsole::commandStarted() noexcept
{
    if (activity >= Activity::Succeeded)
    {
        setActivity(Activity::Idle);
    }
}

bool reconsole::streaming() noexcept
{
    return phase == Phase::Live;
}

void reconsole::commit() noexcept
{
    if (historyEnabled)
    {
        record();
    }
    publish(false);
    if (historyEnabled && (phase == Phase::Live || phase == Phase::Preview))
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
    if (input)
    {
        publish(true);
        if (historyEnabled)
        {
            rc_history_boundary();
        }
        rc_drain();
    }
}

extern "C" HRESULT rc_size(int* cols, int* rows) noexcept
try
{
    const ConsoleLock lock;
    auto& console = ServiceLocator::LocateGlobals().getConsoleInformation();
    RETURN_HR_IF(E_PENDING, WI_IsFlagClear(console.Flags, CONSOLE_INITIALIZED));
    const auto size = console.GetActiveOutputBuffer().GetViewport().Dimensions();
    *cols = size.width;
    *rows = size.height;
    return S_OK;
}
CATCH_RETURN()

static HRESULT resizeLocked(int cols, int rows)
{
    auto& console = ServiceLocator::LocateGlobals().getConsoleInformation();
    RETURN_HR_IF(E_PENDING, WI_IsFlagClear(console.Flags, CONSOLE_INITIALIZED));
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
