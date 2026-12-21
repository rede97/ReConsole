#include "host/precomp.h"
#include "host/inputBuffer.hpp"
#include "interactivity/inc/ServiceLocator.hpp"
#include "types/inc/utils.hpp"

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

    void append_page(std::string& out, const SCREEN_INFORMATION& screen, const TextBuffer& buffer, til::size size)
    {
        // DECSET 1049 saves the cursor before entering the alternate page.
        // The host restores those coordinates, not the reflowed text offset.
        const auto& cursor = screen.GetTextBuffer().GetCursor();
        const auto pos = cursor.GetPosition();
        const auto page = &buffer == &screen.GetTextBuffer() ? screen.GetVtPageArea() : buffer.GetSize();
        const auto top = std::clamp(pos.y - size.height + 1, page.Top(), std::max(page.Top(), page.BottomExclusive() - size.height));
        const auto bottom = std::min(page.BottomExclusive(), top + size.height);
        const auto wrap = WI_IsFlagSet(screen.OutputMode, ENABLE_WRAP_AT_EOL_OUTPUT);
        const auto pending = wrap && cursor.GetDelayEOLWrap() == pos && pos.x + 1 == size.width && pos.y >= top && pos.y < bottom;

        out += "\x1b[?25l\x1b[?7l\x1b[0m\x1b[0\"q\x1b[H\x1b[2J";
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
            if (limit == 0 && rendition == LineRendition::SingleWidth)
                return;

            fmt::format_to(std::back_inserter(out), FMT_COMPILE("\x1b[{};1H"), y - top + 1);
            if (rendition == LineRendition::DoubleWidth) out += "\x1b#6";
            if (rendition == LineRendition::DoubleHeightTop) out += "\x1b#3";
            if (rendition == LineRendition::DoubleHeightBottom) out += "\x1b#4";
            til::CoordType x = 0;
            til::CoordType boundary = 0;
            for (const auto& run : runs)
            {
                if (x >= limit) break;
                boundary += run.length;
                // A native attribute change can bisect a wide glyph. Use the
                // leading cell's style and emit the entire cluster exactly once.
                const auto end = std::min(limit, row.AdjustToGlyphEnd(boundary));
                if (x < end)
                {
                    set_style(out, current, run.value);
                    append_text(out, row.GetText(x, end));
                    x = end;
                }
            }
        };
        for (auto y = top; y < bottom; ++y)
        {
            if (!pending || y != pos.y) paint(y);
        }

        if (wrap) out += "\x1b[?7h";
        if (pending)
            paint(pos.y); // A CUP after this would cancel the pending wrap.
        else
            fmt::format_to(std::back_inserter(out), FMT_COMPILE("\x1b[{};{}H"), std::clamp(pos.y - top + 1, 1, size.height), std::clamp(pos.x + 1, 1, size.width));
        set_style(out, current, screen.GetAttributes());
        const auto type = cursor.GetType();
        const auto shape = type == CursorType::FullBox ? 1 : type == CursorType::Underscore ? 3 : type == CursorType::VerticalBar ? 5 : 0;
        fmt::format_to(std::back_inserter(out), FMT_COMPILE("\x1b[{} q"), shape && !cursor.IsBlinking() ? shape + 1 : shape);
        if (!shape && !cursor.IsBlinking()) out += "\x1b[?12l";
        if (cursor.IsVisible()) out += "\x1b[?25h";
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
        if (!vt.IsTrackingMouseInput() && WI_IsFlagSet(input->InputMode, ENABLE_MOUSE_INPUT) && WI_IsFlagClear(console.Flags, CONSOLE_QUICK_EDIT_MODE))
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
