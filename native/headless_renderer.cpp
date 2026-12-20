// Headless invalidation sink for TerminalCore. It deliberately has no render
// engines, timers, window handles, device contexts, or rendering thread.
#include <LibraryIncludes.h>
#include "../renderer/base/renderer.hpp"

using namespace Microsoft::Console::Render;
using namespace Microsoft::Console::Types;

Renderer::Renderer(RenderSettings& renderSettings, IRenderData* data) :
    _renderSettings{ renderSettings },
    _pData{ data }
{
}

Renderer::~Renderer() = default;

IRenderData* Renderer::GetRenderData() const noexcept
{
    return _pData;
}

void Renderer::NotifyPaintFrame() noexcept
{
}

void Renderer::SynchronizedOutputChanged() noexcept
{
}

void Renderer::TriggerRedraw(const Viewport&)
{
}

void Renderer::TriggerRedrawAll(bool, bool)
{
}

void Renderer::TriggerScroll()
{
}

void Renderer::TriggerScroll(const til::point*)
{
}

void Renderer::TriggerNewTextNotification(std::wstring_view)
{
}

void Renderer::TriggerSelection()
{
}

void Renderer::UpdateSoftFont(std::span<const uint16_t>, til::size, size_t)
{
}
