# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.

# Builds each test homebrew program (a folder with a main.c) into
# $(OUT)/<folder>.nro, with devkitA64 and libnx. The compiler and linker
# flags are those of the libnx application template
# (switchbrew/switch-examples, templates/application/Makefile).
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
LIBNX := $(DEVKITPRO)/libnx

ARCH := -march=armv8-a+crc+crypto -mtune=cortex-a57 -mtp=soft -fPIE
CFLAGS := -g -Wall -Werror -O2 -ffunction-sections $(ARCH) -D__SWITCH__ -I$(LIBNX)/include
LDFLAGS := -specs=$(LIBNX)/switch.specs -g $(ARCH) -L$(LIBNX)/lib
LIBS := -lnx

PROGRAMS := $(patsubst %/main.c,%,$(wildcard */main.c))

all: $(PROGRAMS:%=$(OUT)/%.nro)

$(OUT)/%.elf: %/main.c Makefile
	@mkdir -p $(OUT)
	$(CC) $(CFLAGS) $(LDFLAGS) $< $(LIBS) -o $@

$(OUT)/%.nro: $(OUT)/%.elf
	$(ELF2NRO) $< $@

.PHONY: all
.SECONDARY:
