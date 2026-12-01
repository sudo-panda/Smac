// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

// A libnx program for the tests of controller types. It supports the
// standard styles for eight players and the handheld npad, waits until
// the handheld npad is connected, and prints, for players 1 to 5 and the
// handheld npad, the style set, the device type, the applet footer type
// and the buttons.

#include <stdio.h>
#include <string.h>

#include <switch.h>

// Starts only sm: and hid before main. The libnx __appInit also starts
// other services.
void __appInit(void) {
    Result rc = smInitialize();
    if (R_FAILED(rc))
        diagAbortWithResult(rc);
    rc = hidInitialize();
    if (R_FAILED(rc))
        diagAbortWithResult(rc);
}

void __appExit(void) {
    hidExit();
    smExit();
}

static void print(const char *text) {
    svcOutputDebugString(text, strlen(text));
}

static void show(const char *name, HidNpadIdType id) {
    PadState pad;
    padInitialize(&pad, id);
    padUpdate(&pad);
    char text[160];
    snprintf(text, sizeof(text), "%s: style 0x%x, device type 0x%x, footer %u, buttons 0x%llx",
        name, (unsigned)hidGetNpadStyleSet(id), (unsigned)hidGetNpadDeviceType(id),
        (unsigned)hidGetAppletFooterUiTypes(id), (unsigned long long)padGetButtons(&pad));
    print(text);
}

int main(int argc, char *argv[]) {
    padConfigureInput(8, HidNpadStyleSet_NpadStandard);
    // Up to one second, one check each millisecond.
    for (int i = 0; i < 1000 && hidGetNpadStyleSet(HidNpadIdType_Handheld) == 0; i++)
        svcSleepThread(1000000);
    // One more update, so each LIFO has an entry.
    svcSleepThread(10000000);
    static const char *names[] = { "player 1", "player 2", "player 3", "player 4", "player 5" };
    for (int i = 0; i < 5; i++)
        show(names[i], HidNpadIdType_No1 + i);
    show("handheld", HidNpadIdType_Handheld);
    return 0;
}
