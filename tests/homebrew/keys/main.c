// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

// A libnx program for the keyboard tests. It waits until the pad of
// player 1 is connected and prints "ready". Then it prints the buttons
// and the sticks each time they change, and ends after Plus is pressed
// and released, or after two seconds.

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
    // One update each millisecond, for up to two seconds.
    int updates = 0;
    for (; updates < 2000 && !padIsConnected(&pad); updates++) {
        padUpdate(&pad);
        svcSleepThread(1000000);
    }
    if (!padIsConnected(&pad)) {
        print("not connected");
        return 0;
    }
    print("ready");
    u64 last_buttons = 0;
    HidAnalogStickState last_left = {0}, last_right = {0};
    bool plus = false;
    for (; updates < 2000; updates++) {
        padUpdate(&pad);
        u64 buttons = padGetButtons(&pad);
        HidAnalogStickState left = padGetStickPos(&pad, 0);
        HidAnalogStickState right = padGetStickPos(&pad, 1);
        if (buttons != last_buttons || left.x != last_left.x || left.y != last_left.y
                || right.x != last_right.x || right.y != last_right.y) {
            char text[128];
            snprintf(text, sizeof(text), "buttons 0x%llx, left %d %d, right %d %d",
                (unsigned long long)buttons, (int)left.x, (int)left.y, (int)right.x, (int)right.y);
            print(text);
            if (plus && !(buttons & HidNpadButton_Plus))
                return 0;
            plus = plus || (buttons & HidNpadButton_Plus);
            last_buttons = buttons;
            last_left = left;
            last_right = right;
        }
        svcSleepThread(1000000);
    }
    print("timeout");
    return 0;
}
