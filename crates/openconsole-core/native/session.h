#pragma once

class TextBuffer;

namespace Microsoft::Console::VirtualTerminal
{
    class StateMachine;
}

namespace reconsole
{
    // Set exactly once before the first ConDrv worker is created. All other
    // session state (including the snapshot/live boundary) uses LockConsole.
    inline bool persistent = false;
    inline bool historyEnabled = false;
    void dirty(const TextBuffer& buffer, int row) noexcept;
    void scrolling(const TextBuffer& buffer) noexcept;
    void scrollRows(const TextBuffer& buffer, int firstRow, int size, int delta) noexcept;
    void record() noexcept;
    inline int firstConsoleArg = 1;
    bool streaming() noexcept;
    inline bool forwarding() noexcept { return !persistent || streaming(); }
    // Bound by the upstream output parser constructor. Query the active
    // instance, not the last parser that happened to consume a string.
    using Parser = Microsoft::Console::VirtualTerminal::StateMachine;
    inline bool (*atGround)(const Parser&) noexcept = nullptr;
    // Wire values 0..4 match DispatchTypes::TaskbarState.
    enum class Activity : uint8_t
    {
        Idle = 0,
        Progress = 1,
        Error = 2,
        Indeterminate = 3,
        Paused = 4,
        Succeeded = 5,
        Failed = 6,
        Finished = 7,
    };
    void setActivity(Activity kind, uint8_t percent = 0) noexcept;
    void resetActivity() noexcept;
    void commandStarted() noexcept;
    void commandFinished(std::optional<unsigned int> code) noexcept;
    void recordVt(std::wstring_view text) noexcept;
    void commit() noexcept;
    void output(std::string_view bytes) noexcept;
    void finish() noexcept;
}
