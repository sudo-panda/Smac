// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

// The milestone 8 test program: a libnx program in a test ExeFS. The test
// rtld starts it as an NSO. It mounts the RomFS of the process through
// fsp-srv, and prints two files of its romfs folder.

#include <stdio.h>
#include <string.h>

#include <switch.h>

static void print(const char *text) {
    svcOutputDebugString(text, strlen(text));
}

// Starts only sm:, fsp-srv and the RomFS before main. The libnx __appInit
// also starts other services.
void __appInit(void) {
    Result rc = smInitialize();
    if (R_FAILED(rc))
        diagAbortWithResult(rc);
    rc = fsInitialize();
    if (R_FAILED(rc))
        diagAbortWithResult(rc);
    rc = romfsInit();
    if (R_FAILED(rc))
        diagAbortWithResult(rc);
}

void __appExit(void) {
    romfsExit();
    fsExit();
    smExit();
}

static void print_file(const char *path) {
    FILE *file = fopen(path, "r");
    if (file == NULL) {
        print("fopen failed");
        return;
    }
    char text[128];
    size_t size = fread(text, 1, sizeof(text) - 1, file);
    fclose(file);
    text[size] = '\0';
    print(text);
}

int main(int argc, char *argv[]) {
    print("main started");
    print_file("romfs:/hello.txt");
    print_file("romfs:/folder/nested.txt");
    return 0;
}
