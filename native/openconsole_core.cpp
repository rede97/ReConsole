#include "include/openconsole_core.h"

#include "pch.h"
#include <windows.h>

#include <algorithm>
#include <exception>
#include <limits>
#include <memory>
#include <new>
#include <string>
#include <string_view>

#include "Terminal.hpp"
#include "../renderer/inc/DummyRenderer.hpp"

namespace
{
thread_local std::string lastError;

OcResult fail(const OcResult code, std::string message) noexcept
{
    try
    {
        lastError = std::move(message);
    }
    catch (...)
    {
    }
    return code;
}

OcResult invalidArgument(const char* message) noexcept
{
    return fail(OC_ERROR_INVALID_ARGUMENT, message);
}

bool validSize(const int32_t columns, const int32_t rows) noexcept
{
    return columns >= MINIMUM_VISIBLE_CELLS && rows >= MINIMUM_VISIBLE_CELLS &&
           columns <= SHRT_MAX && rows <= SHRT_MAX;
}

std::string utf8FromWide(const std::wstring_view input)
{
    if (input.empty())
    {
        return {};
    }
    if (input.size() > static_cast<size_t>(std::numeric_limits<int>::max()))
    {
        throw std::length_error{ "terminal snapshot is too large" };
    }

    const auto length = WideCharToMultiByte(CP_UTF8, WC_ERR_INVALID_CHARS, input.data(), static_cast<int>(input.size()), nullptr, 0, nullptr, nullptr);
    if (length <= 0)
    {
        throw std::runtime_error{ "failed to convert the terminal snapshot to UTF-8" };
    }

    std::string result(static_cast<size_t>(length), '\0');
    if (WideCharToMultiByte(CP_UTF8, WC_ERR_INVALID_CHARS, input.data(), static_cast<int>(input.size()), result.data(), length, nullptr, nullptr) != length)
    {
        throw std::runtime_error{ "failed to convert the terminal snapshot to UTF-8" };
    }
    return result;
}
}

struct OcTerminal
{
    OcTerminal(const int32_t columns, const int32_t rows, const int32_t scrollback) :
        renderer{ &terminal }
    {
        terminal.Create({ columns, rows }, scrollback, renderer);

        // Headless consumers receive text through the snapshot API. External
        // side effects requested by VT sequences are intentionally ignored.
        terminal.SetWarningBellCallback([] {});
        terminal.SetTitleChangedCallback([](std::wstring_view) {});
        terminal.SetCopyToClipboardCallback([](wil::zwstring_view) {});
        terminal.SetPlayMidiNoteCallback([](int, int, std::chrono::microseconds) {});
    }

    Microsoft::Terminal::Core::Terminal terminal;
    DummyRenderer renderer;
    std::string snapshot;
};

OcResult oc_terminal_create(const int32_t columns, const int32_t rows, const int32_t scrollback, OcTerminal** const output) noexcept
{
    lastError.clear();
    if (!output || *output)
    {
        return invalidArgument("output must point to a null terminal handle");
    }
    if (!validSize(columns, rows))
    {
        return invalidArgument("columns and rows must each be between 2 and 32767");
    }
    if (scrollback < 0 || scrollback > SHRT_MAX - rows)
    {
        return invalidArgument("rows plus scrollback must not exceed 32767");
    }

    try
    {
        auto value = std::make_unique<OcTerminal>(columns, rows, scrollback);
        *output = value.release();
        return OC_OK;
    }
    catch (const std::exception& error)
    {
        return fail(OC_ERROR_NATIVE, error.what());
    }
    catch (...)
    {
        return fail(OC_ERROR_NATIVE, "unknown native terminal initialization error");
    }
}

void oc_terminal_destroy(OcTerminal* const terminal) noexcept
{
    delete terminal;
}

OcResult oc_terminal_write(OcTerminal* const terminal, const uint8_t* const utf8, const size_t length) noexcept
{
    lastError.clear();
    if (!terminal || (!utf8 && length != 0))
    {
        return invalidArgument("terminal and non-empty input must not be null");
    }
    if (length == 0)
    {
        return OC_OK;
    }
    if (length > static_cast<size_t>(std::numeric_limits<int>::max()))
    {
        return invalidArgument("one write must not exceed INT_MAX bytes");
    }

    try
    {
        const auto input = reinterpret_cast<const char*>(utf8);
        const auto inputLength = static_cast<int>(length);
        const auto wideLength = MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS, input, inputLength, nullptr, 0);
        if (wideLength <= 0)
        {
            return fail(OC_ERROR_INVALID_UTF8, "input is not valid UTF-8");
        }

        std::wstring wide(static_cast<size_t>(wideLength), L'\0');
        if (MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS, input, inputLength, wide.data(), wideLength) != wideLength)
        {
            return fail(OC_ERROR_INVALID_UTF8, "input is not valid UTF-8");
        }

        const auto lock = terminal->terminal.LockForWriting();
        terminal->terminal.Write(wide);
        return OC_OK;
    }
    catch (const std::exception& error)
    {
        return fail(OC_ERROR_NATIVE, error.what());
    }
    catch (...)
    {
        return fail(OC_ERROR_NATIVE, "unknown native terminal write error");
    }
}

OcResult oc_terminal_resize(OcTerminal* const terminal, const int32_t columns, const int32_t rows) noexcept
{
    lastError.clear();
    if (!terminal)
    {
        return invalidArgument("terminal must not be null");
    }
    if (!validSize(columns, rows))
    {
        return invalidArgument("columns and rows must each be between 2 and 32767");
    }

    const auto lock = terminal->terminal.LockForWriting();
    const auto result = terminal->terminal.UserResize({ columns, rows });
    if (FAILED(result))
    {
        return fail(OC_ERROR_NATIVE, "terminal resize failed with HRESULT " + std::to_string(result));
    }
    return OC_OK;
}

OcResult oc_terminal_text(OcTerminal* const terminal, const bool visibleOnly, const uint8_t** const text, size_t* const length) noexcept
{
    lastError.clear();
    if (!terminal || !text || !length)
    {
        return invalidArgument("terminal, text, and length must not be null");
    }

    try
    {
        const auto lock = terminal->terminal.LockForReading();
        const auto& buffer = terminal->terminal.GetTextBuffer();
        const auto viewport = terminal->terminal.GetViewport();
        const auto firstRow = visibleOnly ? viewport.Top() : 0;
        const auto lastRowLimit = visibleOnly ? viewport.BottomInclusive() : buffer.GetSize().BottomInclusive();
        const auto lastContentRow = std::max(buffer.GetLastNonSpaceCharacter().y, buffer.GetCursor().GetPosition().y);
        const auto lastRow = std::min(lastContentRow, lastRowLimit);

        std::wstring wide;
        if (firstRow <= lastRow)
        {
            const TextBuffer::CopyRequest request{
                buffer,
                { 0, firstRow },
                { buffer.GetSize().RightInclusive(), lastRow },
                false,
                true,
                true,
                false,
                true
            };
            wide = buffer.GetPlainText(request);
        }

        terminal->snapshot = utf8FromWide(wide);
        *text = reinterpret_cast<const uint8_t*>(terminal->snapshot.data());
        *length = terminal->snapshot.size();
        return OC_OK;
    }
    catch (const std::exception& error)
    {
        return fail(OC_ERROR_NATIVE, error.what());
    }
    catch (...)
    {
        return fail(OC_ERROR_NATIVE, "unknown native terminal snapshot error");
    }
}

OcResult oc_terminal_cursor(OcTerminal* const terminal, int32_t* const column, int32_t* const row, bool* const visible) noexcept
{
    lastError.clear();
    if (!terminal || !column || !row || !visible)
    {
        return invalidArgument("terminal and all cursor outputs must not be null");
    }

    const auto lock = terminal->terminal.LockForReading();
    const auto position = terminal->terminal.GetViewportRelativeCursorPosition();
    *column = position.x;
    *row = position.y;
    *visible = terminal->terminal.GetTextBuffer().GetCursor().IsVisible();
    return OC_OK;
}

const char* oc_terminal_last_error(const OcTerminal*) noexcept
{
    return lastError.c_str();
}
