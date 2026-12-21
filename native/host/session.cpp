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

    std::unique_ptr<Input> input;
    bool partial = false;
    bool resync = false;
    bool lagging = false;

    void snapshot()
    {
        const auto vt = reconsole_snapshot();
        THROW_HR_IF(HRESULT_FROM_WIN32(ERROR_BUFFER_OVERFLOW), !rc_enqueue(vt.data(), vt.size(), true));
    }
}

bool reconsole::streaming() noexcept
{
    return input && !resync && !lagging;
}

void reconsole::boundary(const bool ground)
{
    partial = !ground;
    if (ground && resync)
    {
        // GetVtWriterForBuffer was empty at the start of this write. Its
        // effects are all in the buffer now, including the split sequence.
        try
        {
            snapshot();
        }
        catch (...)
        {
            // A failed re-sync must disconnect the peer, not fail the
            // application's WriteConsole call or forward a partial sequence.
            rc_abort_stream();
            lagging = true;
        }
        resync = false;
    }
}

void reconsole::output(const std::string_view bytes) noexcept
{
    if (streaming())
    {
        lagging = !rc_enqueue(bytes.data(), bytes.size(), false);
    }
}

void reconsole::finish() noexcept
{
    if (input)
    {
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

extern "C" HRESULT rc_resize(int cols, int rows) noexcept
try
{
    const ConsoleLock lock;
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
CATCH_RETURN()

extern "C" HRESULT rc_attach() noexcept
try
{
    const ConsoleLock lock;
    auto next = std::make_unique<Input>();
    snapshot();
    resync = partial;
    lagging = false;
    input = std::move(next);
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
    input.reset();
    resync = false;
}

extern "C" void rc_terminate() noexcept
{
    const ConsoleLock lock;
    CloseConsoleProcessState();
}
