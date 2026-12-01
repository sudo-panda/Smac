// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

// A libnx program for the controller tests. It configures one player
// with the standard styles, waits until the pad of player 1 is connected,
// and prints what libnx reads from the shared memory of hid.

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

int main(int argc, char *argv[]) {
    padConfigureInput(1, HidNpadStyleSet_NpadStandard);
    PadState pad;
    padInitializeDefault(&pad);
    // Up to one second, one update each millisecond.
    int updates = 0;
    for (; updates < 1000; updates++) {
        padUpdate(&pad);
        if (padIsConnected(&pad))
            break;
        svcSleepThread(1000000);
    }
    char text[160];
    if (!padIsConnected(&pad)) {
        print("not connected");
        return 0;
    }
    HidAnalogStickState left = padGetStickPos(&pad, 0);
    snprintf(text, sizeof(text), "connected: style 0x%x, device type 0x%x, buttons 0x%llx, left stick %d %d",
        (unsigned)hidGetNpadStyleSet(HidNpadIdType_No1), (unsigned)hidGetNpadDeviceType(HidNpadIdType_No1),
        (unsigned long long)padGetButtons(&pad), (int)left.x, (int)left.y);
    print(text);
    return 0;
}
