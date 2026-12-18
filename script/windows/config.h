// SPDX-License-Identifier: Apache-2.0
#pragma once
#define WITH_TPM2 1
#define USE_OPENSSL_CRYPTO_LIBRARY 1
#define TPM_LIBTPMS_CALLBACKS 1
#define TPM_NV_DISK 1
#define OPENSSL_SUPPRESS_DEPRECATED 1
#define USE_OPENSSL_FUNCTIONS_SYMMETRIC 1
#define USE_OPENSSL_FUNCTIONS_EC 1
#define USE_OPENSSL_FUNCTIONS_ECDSA 1
#define USE_OPENSSL_FUNCTIONS_RSA 1
#define USE_OPENSSL_FUNCTIONS_SSKDF 1
#define USE_EC_POINT_GET_AFFINE_COORDINATES_API 1

#include <stdarg.h>
#include <time.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <io.h>
typedef int clockid_t;
#define CLOCK_REALTIME 0
#define CLOCK_MONOTONIC 1
__declspec(dllimport) unsigned long long __stdcall GetTickCount64(void);
static inline int clock_gettime(clockid_t clock, struct timespec *ts)
{
    if (clock == CLOCK_REALTIME) {
        return timespec_get(ts, TIME_UTC) == TIME_UTC ? 0 : -1;
    }
    unsigned long long now = GetTickCount64();
    ts->tv_sec = now / 1000;
    ts->tv_nsec = (long)(now % 1000) * 1000000;
    return 0;
}
static inline char *strndup(const char *s, size_t n)
{
    size_t len = strnlen(s, n);
    char *result = malloc(len + 1);
    if (result) {
        memcpy(result, s, len);
        result[len] = 0;
    }
    return result;
}
static inline int vasprintf(char **p, const char *fmt, va_list args)
{
    int n = _vscprintf(fmt, args);
    if (n < 0 || !(*p = malloc((size_t)n + 1))) {
        return -1;
    }
    return vsnprintf(*p, (size_t)n + 1, fmt, args);
}
static inline int vdprintf(int fd, const char *fmt, va_list args)
{
    char *s;
    int n = vasprintf(&s, fmt, args);
    if (n < 0) {
        return n;
    }
    int sent = _write(fd, s, n);
    free(s);
    return sent;
}
static inline int dprintf(int fd, const char *fmt, ...)
{
    va_list args;
    va_start(args, fmt);
    int n = vdprintf(fd, fmt, args);
    va_end(args);
    return n;
}
#define LIBTPMS_ATTR_UNUSED __attribute__((unused))
#define STDERR_FILENO 2
#define asprintf TPMLIB_asprintf
int TPMLIB_asprintf(char **, const char *, ...);
