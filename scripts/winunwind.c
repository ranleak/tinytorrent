/*
 * winunwind.c - the missing half of the MinGW unwinder, for TinyTorrent.
 *
 * Rust's `x86_64-pc-windows-gnu` std references libgcc's unwinder
 * (`_Unwind_*` and `_GCC_specific_handler`), which lives in `libgcc_eh.a`.
 * Zig ships mingw-w64 but not libgcc, so we provide the handful of symbols
 * the linker wants. TinyTorrent compiles with `panic = "abort"`, so these
 * paths are unreachable in practice; if one is ever entered we terminate
 * rather than corrupt the process.
 */
#include <stdlib.h>

void _Unwind_Resume(void *ctx) { (void)ctx; abort(); }
void *_Unwind_GetDataRelBase(void *ctx) { (void)ctx; return 0; }
void *_Unwind_GetTextRelBase(void *ctx) { (void)ctx; return 0; }
void *_Unwind_GetLanguageSpecificData(void *ctx) { (void)ctx; return 0; }
void *_Unwind_GetRegionStart(void *ctx) { (void)ctx; return 0; }
void *_Unwind_GetIP(void *ctx) { (void)ctx; return 0; }
int _Unwind_GetIPInfo(void *ctx, int *before) { (void)ctx; if (before) *before = 0; return 0; }
void _Unwind_SetGR(void *ctx, int index, unsigned long long value) {
    (void)ctx; (void)index; (void)value; abort();
}
void _Unwind_SetIP(void *ctx, unsigned long long value) { (void)ctx; (void)value; abort(); }
int _GCC_specific_handler(void *a, void *b, void *c, void *d, void *e) {
    (void)a; (void)b; (void)c; (void)d; (void)e; abort();
}
