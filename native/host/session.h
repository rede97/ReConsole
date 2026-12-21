#pragma once

namespace Microsoft::Console::VirtualTerminal
{
    class StateMachine;
}

namespace reconsole
{
    // Set exactly once before the first ConDrv worker is created. All other
    // session state (including the snapshot/live boundary) uses LockConsole.
    inline bool persistent = false;
    inline int firstConsoleArg = 1;
    bool streaming() noexcept;
    inline bool forwarding() noexcept { return !persistent || streaming(); }
    // Bound by the upstream output parser constructor. Query the active
    // instance, not the last parser that happened to consume a string.
    using Parser = Microsoft::Console::VirtualTerminal::StateMachine;
    inline bool (*atGround)(const Parser&) noexcept = nullptr;
    void commit() noexcept;
    void output(std::string_view bytes) noexcept;
    void finish() noexcept;
}
