// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

// A libnx program for the tests of the mouse. It activates the mouse,
// waits until it is connected and prints "ready". Then, for each change,
// it prints the position, the sums of the moves and of the wheel moves of
// all new entries, and the buttons. It ends when the right button goes
// down, or after two seconds.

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
    hidInitializeMouse();
    HidMouseState states[17];
    int updates = 0;
    // One check each millisecond, for up to two seconds.
    for (; updates < 2000; updates++) {
        if (hidGetMouseStates(states, 1) == 1 && (states[0].attributes & HidMouseAttribute_IsConnected))
            break;
        svcSleepThread(1000000);
    }
    if (updates == 2000) {
        print("not connected");
        return 0;
    }
    u64 last = states[0].sampling_number;
    int moved_x = 0, moved_y = 0, wheel_x = 0, wheel_y = 0;
    HidMouseState shown = states[0];
    print("ready");
    for (; updates < 2000; updates++) {
        size_t count = hidGetMouseStates(states, 17);
        // The newest entry is first: the sums take the new ones, oldest
        // first.
        for (size_t i = count; i-- > 0;) {
            if (states[i].sampling_number <= last)
                continue;
            moved_x += states[i].delta_x;
            moved_y += states[i].delta_y;
            wheel_x += states[i].wheel_delta_x;
            wheel_y += states[i].wheel_delta_y;
            last = states[i].sampling_number;
        }
        HidMouseState now = states[0];
        if (now.x != shown.x || now.y != shown.y || now.buttons != shown.buttons
                || wheel_x != 0 || wheel_y != 0) {
            char text[128];
            snprintf(text, sizeof(text), "x %d, y %d, moved %d %d, wheel %d %d, buttons 0x%x",
                now.x, now.y, moved_x, moved_y, wheel_x, wheel_y, (unsigned)now.buttons);
            print(text);
            if (now.buttons & HidMouseButton_Right)
                return 0;
            shown = now;
            wheel_x = wheel_y = 0;
        }
        svcSleepThread(1000000);
    }
    print("timeout");
    return 0;
}
