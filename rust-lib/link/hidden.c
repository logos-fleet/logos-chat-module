/* [G1035; Fable's chat-module-aws-lc-hooks ruling, H1, H5; storage's and core's hidden.c, G934]
 * Closes aws-lc's five weak allocator hooks in libchat_module, on every ELF target (Linux,
 * Android). aws-lc, which libchat's TLS brings in through aws-lc-sys 0.41.0, declares sdallocx
 * and OPENSSL_memory_alloc, _free, _get_size and _realloc weak on ELF (crypto/mem.c l.47 and
 * l.67-70, by WEAK_SYMBOL_FUNC in crypto/internal.h). Left alone, each stays an undefined
 * symbol in the library's dynamic table, where any other library in the process could define
 * it: the four would take over aws-lc's allocations, and another allocator's sdallocx would
 * free memory that malloc handed out.
 *
 * This object declares the same five names weak and hidden. The linker merges a symbol's
 * visibility to the most constraining one, so each becomes a hidden undefined weak symbol,
 * which a shared library resolves to 0 when it is linked: nothing dynamic, nothing another
 * library can bind. aws-lc reads a null hook as absent (mem.c l.124, l.186, l.224, l.231) and
 * frees with free() when sdallocx is null (l.203-207), as it does today when nothing defines
 * them. The array only makes the compiler emit the five symbols; nothing here runs.
 *
 * build.rs compiles it and gives the object itself to the cdylib's link, beside the version
 * script: the script decides what the library exports, this object five things it imports. No
 * source of libchat or aws-lc changes. Never `--defsym` (ld.bfd turns the null hook into the
 * load address) and never `-z nodynamic-undefined-weak` (it changes every other weak
 * reference). Mach-O has no such hooks.
 */
#include <stddef.h>
extern void sdallocx(void *, size_t, int) __attribute__((weak, visibility("hidden")));
extern void *OPENSSL_memory_alloc(size_t) __attribute__((weak, visibility("hidden")));
extern void OPENSSL_memory_free(void *) __attribute__((weak, visibility("hidden")));
extern size_t OPENSSL_memory_get_size(void *) __attribute__((weak, visibility("hidden")));
extern void *OPENSSL_memory_realloc(void *, size_t) __attribute__((weak, visibility("hidden")));
__attribute__((used)) static void *const lcn_closed_hooks[] = {
    (void *)sdallocx, (void *)OPENSSL_memory_alloc, (void *)OPENSSL_memory_free,
    (void *)OPENSSL_memory_get_size, (void *)OPENSSL_memory_realloc};
