#pragma once

namespace reconsole
{
    // Set exactly once before the first ConDrv worker is created. All other
    // session state (including the snapshot/live boundary) uses LockConsole.
    inline bool persistent = false;
    bool streaming() noexcept;
    inline bool forwarding() noexcept { return !persistent || streaming(); }
    void boundary(bool ground);
    void output(std::string_view bytes) noexcept;
    void finish() noexcept;
}
