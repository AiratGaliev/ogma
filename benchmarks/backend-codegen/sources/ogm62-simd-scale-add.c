#include <stddef.h>
#include <stdint.h>

/*
 * Deliberately bounded codegen probe, not a JavaScript/TypedArray ABI.
 * The caller must pass disjoint buffers. `restrict` makes that
 * precondition visible to LLVM's loop vectorizer.
 */
__attribute__((noinline))
size_t ogma_simd_scale_add(
    const double *restrict left,
    const double *restrict right,
    double *restrict output,
    size_t length,
    double scale
) {
    for (size_t index = 0; index < length; ++index) {
        output[index] = left[index] * scale + right[index];
    }
    return length;
}
