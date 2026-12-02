// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

// A libnx program for the tests of the keyboard. It activates the
// keyboard and waits for an entry with a newer sampling number than the
// first entry. It prints the modifiers and the keys of that entry, or "no
// update" after two seconds.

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
    hidInitializeKeyboard();
    HidKeyboardState states[1];
    bool have_first = false;
    u64 first = 0;
    // One check each millisecond, for up to two seconds.
    for (int checks = 0; checks < 2000; checks++) {
        if (hidGetKeyboardStates(states, 1) == 1) {
            if (!have_first) {
                first = states[0].sampling_number;
                have_first = true;
            } else if (states[0].sampling_number > first) {
                u64 keys = states[0].keys[0] | states[0].keys[1] | states[0].keys[2] | states[0].keys[3];
                char text[64];
                snprintf(text, sizeof(text), "updated: modifiers 0x%lx, keys 0x%lx", states[0].modifiers, keys);
                print(text);
                return 0;
            }
        }
        svcSleepThread(1000000);
    }
    print("no update");
    return 0;
}
