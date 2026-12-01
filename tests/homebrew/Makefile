# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.

# Builds the test homebrew programs with devkitA64, libnx and switch-tools.
# The compiler and linker flags are those of the libnx application
# template (switchbrew/switch-examples, templates/application/Makefile).
#
# - A folder with a main.c is a program: $(OUT)/<folder>.nro.
# - A folder with a main.c and an npdm.json is a test ExeFS:
#   $(OUT)/<folder>/exefs/ with the test runtime linker as rtld, the
#   program as main and main.npdm, and $(OUT)/<folder>/romfs/, a copy of
#   its romfs folder.
# - rtld/ is the test runtime linker. It has its own linker script, with
#   the three loadable segments that elf2nso takes.
#
#   make -C tests/homebrew OUT=<absolute path>
#
# The tests build into Cargo's test folder. See README.md.
#
# pacman gives installed files the build date of their package, so make
# cannot see a devkitPro update. After an update, rebuild with make -B.

DEVKITPRO ?= /opt/devkitpro
# switch.specs reads DEVKITPRO from the environment.
export DEVKITPRO
OUT ?= $(CURDIR)/../../target/homebrew

CC := $(DEVKITPRO)/devkitA64/bin/aarch64-none-elf-gcc
ELF2NRO := $(DEVKITPRO)/tools/bin/elf2nro
ELF2NSO := $(DEVKITPRO)/tools/bin/elf2nso
NPDMTOOL := $(DEVKITPRO)/tools/bin/npdmtool
LIBNX := $(DEVKITPRO)/libnx

ARCH := -march=armv8-a+crc+crypto -mtune=cortex-a57 -mtp=soft -fPIE
CFLAGS := -g -Wall -Werror -O2 -ffunction-sections $(ARCH) -D__SWITCH__ -I$(LIBNX)/include
LDFLAGS := -specs=$(LIBNX)/switch.specs -g $(ARCH) -L$(LIBNX)/lib
LIBS := -lnx

EXEFS := $(patsubst %/npdm.json,%,$(wildcard */npdm.json))
PROGRAMS := $(filter-out $(EXEFS),$(patsubst %/main.c,%,$(wildcard */main.c)))
EXEFS_FILES := $(foreach name,$(EXEFS),$(addprefix $(OUT)/$(name)/,\
	exefs/rtld exefs/main exefs/main.npdm romfs.copied))

all: $(PROGRAMS:%=$(OUT)/%.nro) $(EXEFS_FILES)

$(OUT)/%.elf: %/main.c Makefile
	@mkdir -p $(OUT)
	$(CC) $(CFLAGS) $(LDFLAGS) $< $(LIBS) -o $@

$(OUT)/%.nro: $(OUT)/%.elf
	$(ELF2NRO) $< $@

$(OUT)/rtld.elf: rtld/rtld.s rtld/rtld.ld Makefile
	@mkdir -p $(OUT)
	$(CC) -nostdlib -nostartfiles -static -T rtld/rtld.ld $< -o $@

$(OUT)/%/exefs/rtld: $(OUT)/rtld.elf
	@mkdir -p $(dir $@)
	$(ELF2NSO) $< $@

$(OUT)/%/exefs/main: $(OUT)/%.elf
	@mkdir -p $(dir $@)
	$(ELF2NSO) $< $@

$(OUT)/%/exefs/main.npdm: %/npdm.json
	@mkdir -p $(dir $@)
	$(NPDMTOOL) $< $@

# A copy of the romfs folder, again after a change of one of its files.
.SECONDEXPANSION:
$(OUT)/%/romfs.copied: $$(shell find $$*/romfs) Makefile
	rm -rf $(OUT)/$*/romfs
	@mkdir -p $(OUT)/$*
	cp -R $*/romfs $(OUT)/$*/romfs
	touch $@

.PHONY: all
.SECONDARY:
