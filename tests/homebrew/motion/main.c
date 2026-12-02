// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

// A libnx program for the tests of six-axis sensors. It waits until
// player 3 is connected, gets the six-axis sensor handles of player 1
// (FullKey), player 2 (JoyDual, two sensors) and player 3 (JoyRight),
// starts the sensors, and prints the newest state of each: acceleration,
// angular velocity, delta time and attributes, and for player 1 also the
// angle and the direction. Then it stops the sensors.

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

static void show(const char *name, HidSixAxisSensorHandle handle, bool orientation) {
    HidSixAxisSensorState state = {0};
    size_t count = hidGetSixAxisSensorStates(handle, &state, 1);
    char text[256];
    snprintf(text, sizeof(text),
        "%s: %zu state, acceleration %.2f %.2f %.2f, angular velocity %.2f %.2f %.2f, "
        "delta %llu ns, attributes 0x%x",
        name, count, state.acceleration.x, state.acceleration.y, state.acceleration.z,
        state.angular_velocity.x, state.angular_velocity.y, state.angular_velocity.z,
        (unsigned long long)state.delta_time, (unsigned)state.attributes);
    print(text);
    if (orientation) {
        snprintf(text, sizeof(text),
            "%s: angle %.2f %.2f %.2f, direction %.2f %.2f %.2f / %.2f %.2f %.2f / %.2f %.2f %.2f",
            name, state.angle.x, state.angle.y, state.angle.z,
            state.direction.direction[0][0], state.direction.direction[0][1],
            state.direction.direction[0][2], state.direction.direction[1][0],
            state.direction.direction[1][1], state.direction.direction[1][2],
            state.direction.direction[2][0], state.direction.direction[2][1],
            state.direction.direction[2][2]);
        print(text);
    }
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
    padConfigureInput(8, HidNpadStyleSet_NpadStandard);
    // Up to one second, one check each millisecond.
    for (int i = 0; i < 1000 && hidGetNpadStyleSet(HidNpadIdType_No3) == 0; i++)
        svcSleepThread(1000000);
    HidSixAxisSensorHandle handles[4];
    check("handles 1", hidGetSixAxisSensorHandles(&handles[0], 1, HidNpadIdType_No1,
        HidNpadStyleTag_NpadFullKey));
    check("handles 2", hidGetSixAxisSensorHandles(&handles[1], 2, HidNpadIdType_No2,
        HidNpadStyleTag_NpadJoyDual));
    check("handles 3", hidGetSixAxisSensorHandles(&handles[3], 1, HidNpadIdType_No3,
        HidNpadStyleTag_NpadJoyRight));
    for (int i = 0; i < 4; i++)
        check("start", hidStartSixAxisSensor(handles[i]));
    // A few more updates, so each LIFO has new entries.
    svcSleepThread(20000000);
    show("player 1", handles[0], true);
    show("player 2 left", handles[1], false);
    show("player 2 right", handles[2], false);
    show("player 3", handles[3], false);
    for (int i = 0; i < 4; i++)
        check("stop", hidStopSixAxisSensor(handles[i]));
    print("stopped");
    return 0;
}
