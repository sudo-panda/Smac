// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

// A libnx program for the event tests. It gets a readable event from the
// test service "smac:t" (command 3), waits for it before and after the
// service signals it (command 4), resets it twice, and then lets a second
// thread wait for it until the main thread signals it again.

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

static Handle event;

static void waiter(void *argument) {
    s32 index = -1;
    Result rc = svcWaitSynchronization(&index, &event, 1, UINT64_MAX);
    char text[64];
    snprintf(text, sizeof(text), "waiter: result 0x%x, index %d", (unsigned)rc, (int)index);
    print(text);
}

int main(int argc, char *argv[]) {
    Service test;
    Result rc = smGetService(&test, "smac:t");
    if (R_SUCCEEDED(rc))
        rc = serviceDispatch(&test, 3,
            .out_handle_attrs = { SfOutHandleAttr_HipcCopy },
            .out_handles = &event,
        );
    if (R_FAILED(rc)) {
        print("no event");
        return 0;
    }
    s32 index = -1;
    Result results[5];
    // Not signaled: the wait times out.
    results[0] = svcWaitSynchronization(&index, &event, 1, 0);
    serviceDispatch(&test, 4);
    results[1] = svcWaitSynchronization(&index, &event, 1, UINT64_MAX);
    results[2] = svcResetSignal(event);
    // Not signaled any more.
    results[3] = svcResetSignal(event);
    results[4] = svcResetSignal(INVALID_HANDLE);
    char text[128];
    int length = snprintf(text, sizeof(text), "results:");
    for (int i = 0; i < 5; i++)
        length += snprintf(text + length, sizeof(text) - length, " 0x%x", (unsigned)results[i]);
    snprintf(text + length, sizeof(text) - length, ", index %d", (int)index);
    print(text);

    Thread thread;
    rc = threadCreate(&thread, waiter, NULL, NULL, 0x4000, 0x2c, -2);
    if (R_SUCCEEDED(rc))
        rc = threadStart(&thread);
    if (R_FAILED(rc)) {
        print("no thread");
        return 0;
    }
    // The waiter waits before the signal.
    svcSleepThread(20000000);
    print("signal");
    serviceDispatch(&test, 4);
    threadWaitForExit(&thread);
    threadClose(&thread);
    serviceClose(&test);
    return 0;
}
