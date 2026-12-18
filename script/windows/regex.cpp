// SPDX-License-Identifier: Apache-2.0
#include "regex.h"
#include <regex>
int regcomp(regex_t *compiled, const char *pattern, int)
{
    try {
        *compiled = new std::regex(pattern, std::regex::extended);
        return 0;
    } catch (...) {
        return -1;
    }
}
int regexec(const regex_t *compiled, const char *input, size_t count,
            regmatch_t *out, int)
{
    try {
        std::cmatch matches;
        if (!std::regex_search(input, matches,
                               *static_cast<std::regex *>(*compiled)) ||
            count > matches.size()) {
            return REG_NOMATCH;
        }
        for (size_t i = 0; i < count; ++i) {
            out[i].rm_so = matches[i].first - input;
            out[i].rm_eo = matches[i].second - input;
        }
        return 0;
    } catch (...) {
        return REG_NOMATCH;
    }
}
void regfree(regex_t *compiled)
{
    delete static_cast<std::regex *>(*compiled);
}
