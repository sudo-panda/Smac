// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

// A libnx program for the firmware version test. It gets the firmware
// version from set:sys with setsysGetFirmwareVersion (GetFirmwareVersion2,
// command 4), and with GetFirmwareVersion (command 3), and prints both.

#include <stdio.h>
#include <string.h>

#include <switch.h>

// Starts only sm: and set:sys before main. The libnx __appInit also starts
// other services.
void __appInit(void) {
    Result rc = smInitialize();
    if (R_FAILED(rc))
        diagAbortWithResult(rc);
    rc = setsysInitialize();
    if (R_FAILED(rc))
        diagAbortWithResult(rc);
}

void __appExit(void) {
    setsysExit();
    smExit();
}

static void print(const char *text) {
    svcOutputDebugString(text, strlen(text));
}

static void print_version(const char *name, Result rc, const SetSysFirmwareVersion *version) {
    char text[512];
    snprintf(text, sizeof(text), "%s: result 0x%x, %u.%u.%u rev %u.%u, %s, hash \"%s\", %s, %s",
        name, (unsigned)rc, version->major, version->minor, version->micro,
        version->revision_major, version->revision_minor, version->platform,
        version->version_hash, version->display_version, version->display_title);
    print(text);
}

int main(int argc, char *argv[]) {
    SetSysFirmwareVersion version;
    memset(&version, 0xff, sizeof(version));
    Result rc = setsysGetFirmwareVersion(&version);
    print_version("GetFirmwareVersion2", rc, &version);

    memset(&version, 0xff, sizeof(version));
    rc = serviceDispatch(setsysGetServiceSession(), 3,
        .buffer_attrs = { SfBufferAttr_FixedSize | SfBufferAttr_HipcPointer | SfBufferAttr_Out },
        .buffers = { { &version, sizeof(version) } },
    );
    print_version("GetFirmwareVersion", rc, &version);
    return 0;
}
