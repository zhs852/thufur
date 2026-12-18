# SPDX-License-Identifier: Apache-2.0
include $(TPMS)/sources.mk

src = $(TPMS)/src
sources = $(libtpms_la_SOURCES) $(libtpms_tpm2_la_SOURCES)
objects = $(sources:.c=.obj)
includes = -I$(support) -I$(TPMS)/include -I$(TPMS)/include/libtpms \
    -I$(src) -I$(src)/tpm2 -I$(src)/tpm2/crypto -I$(src)/tpm2/crypto/openssl \
    -I../crypto/include -I$(OPENSSL)/include

$(DEPS_ROOT)/lib/tpms.lib: $(objects) regex.obj
	llvm-lib /out:$@ $^

$(objects) regex.obj: ../crypto/.source $(support)/regex.h $(support)/cli.mk

$(objects): %.obj: $(src)/%.c $(TPMS)/sources.mk $(support)/config.h
	$(CC) -std=gnu11 -Wno-unused-value $(includes) -include tpm_library_conf.h -include config.h -c $< -o $@

regex.obj: $(support)/regex.cpp
	$(CC) -std=c++17 -fexceptions -fcxx-exceptions -c $< -o $@
