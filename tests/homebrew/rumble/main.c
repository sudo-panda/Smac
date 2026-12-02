// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

// A libnx program for the tests of vibration. It waits until player 1 is
// connected, initializes the two vibration devices of its Pro Controller,
// prints their type and position, sends a value to the left device with
// hidSendVibrationValue, then values for both devices with
// hidSendVibrationValues: the left value again, and a new right value.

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

static void check(const char *call, Result rc) {
    if (R_FAILED(rc)) {
        char text[64];
        snprintf(text, sizeof(text), "%s: result 0x%x", call, (unsigned)rc);
        print(text);
        diagAbortWithResult(rc);
    }
}

int main(int argc, char *argv[]) {
    padConfigureInput(1, HidNpadStyleSet_NpadStandard);
    // Up to one second, one check each millisecond.
    for (int i = 0; i < 1000 && hidGetNpadStyleSet(HidNpadIdType_No1) == 0; i++)
        svcSleepThread(1000000);
    HidVibrationDeviceHandle handles[2];
    check("initialize", hidInitializeVibrationDevices(handles, 2, HidNpadIdType_No1,
        HidNpadStyleTag_NpadFullKey));
    for (int i = 0; i < 2; i++) {
        HidVibrationDeviceInfo info;
        check("info", hidGetVibrationDeviceInfo(handles[i], &info));
        char text[64];
        snprintf(text, sizeof(text), "device %d: type %u, position %u", i,
            (unsigned)info.type, (unsigned)info.position);
        print(text);
    }
    HidVibrationValue values[2] = {
        { .amp_low = 1.0f, .freq_low = 160.0f, .amp_high = 0.0f, .freq_high = 320.0f },
        { .amp_low = 0.0f, .freq_low = 160.0f, .amp_high = 1.0f, .freq_high = 320.0f },
    };
    check("send", hidSendVibrationValue(handles[0], &values[0]));
    values[1].amp_low = 1.0f;
    values[1].amp_high = 0.0f;
    check("send values", hidSendVibrationValues(handles, values, 2));
    print("sent");
    return 0;
}
