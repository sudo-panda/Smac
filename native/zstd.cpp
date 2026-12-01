// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

// The zstd library of kinnay/zbic (https://github.com/kinnay/zbic, GPL-2.0;
// its zstd files come from Atmosphère), which build.rs downloads at the
// commit in pins.toml. build.rs compiles this file twice: with SMAC_ZBIC 0
// for standard zstd frames, and with SMAC_ZBIC 1 for ZBIC frames. ZBIC is
// zstd with another magic number and another encoding of the FSE tables.
//
// The two copies of zstd.c must not share a symbol. So each copy is in its
// own C++ namespace, and the visibility macros of zstd make its API
// functions static. The system headers come first, so that zstd.c does not
// include them inside the namespace.

#include <assert.h>
#include <errno.h>
#include <inttypes.h>
#include <limits.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#if defined(__ARM_NEON)
#include <arm_neon.h>
#endif

#define ZSTDLIB_VISIBLE static
#define ZSTDLIB_HIDDEN static
#define ZSTDERRORLIB_VISIBLE static
#define ZSTDERRORLIB_HIDDEN static
#define ZDICTLIB_VISIBLE static
#define ZDICTLIB_HIDDEN static
#define ZSTD_ZBIC_SUPPORT SMAC_ZBIC

#if SMAC_ZBIC
#define SMAC_NAMESPACE smac_zbic
#define SMAC_NAME(name) smac_zbic_##name
#else
#define SMAC_NAMESPACE smac_zstd
#define SMAC_NAME(name) smac_zstd_##name
#endif

namespace SMAC_NAMESPACE {
#include "zstd.c"
}

extern "C" size_t SMAC_NAME(decompress)(void* dst, size_t dst_size, const void* src,
                                        size_t src_size) {
    return SMAC_NAMESPACE::ZSTD_decompress(dst, dst_size, src, src_size);
}

extern "C" unsigned SMAC_NAME(is_error)(size_t code) {
    return SMAC_NAMESPACE::ZSTD_isError(code);
}

extern "C" const char* SMAC_NAME(error_name)(size_t code) {
    return SMAC_NAMESPACE::ZSTD_getErrorName(code);
}

extern "C" size_t SMAC_NAME(compress_bound)(size_t size) {
    return SMAC_NAMESPACE::ZSTD_compressBound(size);
}

extern "C" size_t SMAC_NAME(compress)(void* dst, size_t dst_size, const void* src,
                                      size_t src_size, int level) {
    return SMAC_NAMESPACE::ZSTD_compress(dst, dst_size, src, src_size, level);
}
