// SPDX-License-Identifier: Apache-2.0
#pragma once
#include <stddef.h>
typedef void *regex_t;
typedef struct {
    ptrdiff_t rm_so, rm_eo;
} regmatch_t;
#define REG_NOSUB 1
#define REG_EXTENDED 2
#define REG_NOMATCH 1
#ifdef __cplusplus
extern "C" {
#endif
int regcomp(regex_t *, const char *, int);
int regexec(const regex_t *, const char *, size_t, regmatch_t *, int);
void regfree(regex_t *);
#ifdef __cplusplus
}
#endif
