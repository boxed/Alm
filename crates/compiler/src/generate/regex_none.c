/* The regex engine of a program that has no use for one.
 *
 * The engine behind elm/regex (the `alm-regex` glue, with `fancy-regex` and
 * its own copy of the standard library) is 3.5 MB to read at every link and
 * 1.7 MB of every program, and nearly no program mentions a regex. The
 * runtime calls the engine by these five names whether the program does or
 * not, so a program that does not is given these in its place (`link` in
 * `native.rs`, which looks for `Regex` among what the program calls).
 *
 * The runtime compiles one pattern when it starts, for `Regex.never`: that is
 * the null here, as for a pattern that does not compile. Nothing else can be
 * come to without a call the compiler would have seen.
 */
#include <stddef.h>
#include <stdlib.h>

const void *alm_rx_compile(const unsigned char *pat, size_t plen, _Bool ci, _Bool ml) {
    (void)pat; (void)plen; (void)ci; (void)ml;
    return 0;
}

int alm_rx_contains(const void *re, const unsigned char *txt, size_t tlen) {
    (void)re; (void)txt; (void)tlen;
    abort();
}

long long *alm_rx_find(const void *re, const unsigned char *txt, size_t tlen, long long limit, size_t *out_len) {
    (void)re; (void)txt; (void)tlen; (void)limit; (void)out_len;
    abort();
}

long long *alm_rx_split(const void *re, const unsigned char *txt, size_t tlen, long long limit, size_t *out_len) {
    (void)re; (void)txt; (void)tlen; (void)limit; (void)out_len;
    abort();
}

void alm_rx_free(long long *ptr, size_t len) {
    (void)ptr; (void)len;
    abort();
}
