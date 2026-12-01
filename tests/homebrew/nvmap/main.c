// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

// A libnx program for the nvdrv tests. It initializes nvdrv, opens
// /dev/nvmap and /dev/nvhost-ctrl as a framebuffer does, creates an nvmap
// object for a buffer, opens it again by its ID, and closes everything.

#include <malloc.h>
#include <stdio.h>
#include <string.h>

#include <switch.h>

// Starts only sm: before main. The libnx __appInit also starts other
// services.
void __appInit(void) {
    Result rc = smInitialize();
    if (R_FAILED(rc))
        diagAbortWithResult(rc);
}

void __appExit(void) {
    smExit();
}

static void print(const char *text) {
    svcOutputDebugString(text, strlen(text));
}

int main(int argc, char *argv[]) {
    char text[128];
    Result rc = nvInitialize();
    if (R_SUCCEEDED(rc))
        rc = nvMapInit();
    if (R_SUCCEEDED(rc))
        rc = nvFenceInit();
    snprintf(text, sizeof(text), "init: result 0x%x", (unsigned)rc);
    print(text);
    if (R_FAILED(rc))
        return 0;

    void *buffer = memalign(0x20000, 0x10000);
    NvMap map;
    rc = nvMapCreate(&map, buffer, 0x10000, 0x20000, NvKind_Pitch, true);
    snprintf(text, sizeof(text), "create: result 0x%x, handle %u, id %u",
        (unsigned)rc, (unsigned)map.handle, (unsigned)map.id);
    print(text);

    NvMap remote;
    rc = nvMapLoadRemote(&remote, map.id);
    snprintf(text, sizeof(text), "remote: result 0x%x, handle %u, size 0x%x, kind %u",
        (unsigned)rc, (unsigned)remote.handle, (unsigned)remote.size, (unsigned)remote.kind);
    print(text);

    nvMapClose(&remote);
    nvMapClose(&map);
    nvFenceExit();
    nvMapExit();
    // nvExit waits until the transfer memory of nvdrv is unlocked.
    nvExit();
    free(buffer);
    print("closed");
    return 0;
}
