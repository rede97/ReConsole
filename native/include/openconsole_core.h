#pragma once

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
#define OC_NOEXCEPT noexcept
extern "C"
{
#else
#define OC_NOEXCEPT
#endif

typedef struct OcTerminal OcTerminal;

typedef enum OcResult
{
    OC_OK = 0,
    OC_ERROR_INVALID_ARGUMENT = 1,
    OC_ERROR_INVALID_UTF8 = 2,
    OC_ERROR_NATIVE = 3
} OcResult;

OcResult oc_terminal_create(int32_t columns, int32_t rows, int32_t scrollback, OcTerminal** terminal) OC_NOEXCEPT;
void oc_terminal_destroy(OcTerminal* terminal) OC_NOEXCEPT;

OcResult oc_terminal_write(OcTerminal* terminal, const uint8_t* utf8, size_t length) OC_NOEXCEPT;
OcResult oc_terminal_resize(OcTerminal* terminal, int32_t columns, int32_t rows) OC_NOEXCEPT;

// The returned view is owned by the terminal and remains valid until the next
// write, resize, text, or destroy call on that terminal.
OcResult oc_terminal_text(OcTerminal* terminal, bool visible_only, const uint8_t** text, size_t* length) OC_NOEXCEPT;

// Cursor coordinates are zero-based and relative to the visible viewport.
OcResult oc_terminal_cursor(OcTerminal* terminal, int32_t* column, int32_t* row, bool* visible) OC_NOEXCEPT;

// The returned error view is thread-local and valid until the next API call on
// the same thread. Passing null retrieves a terminal creation error.
const char* oc_terminal_last_error(const OcTerminal* terminal) OC_NOEXCEPT;

#ifdef __cplusplus
}
#endif
#undef OC_NOEXCEPT
