// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

// A libnx program for the thread tests. It starts two threads on cores 0
// and 1. Each thread marks that it runs, then waits for the other thread
// to run, for at most one second of the system counter. Only threads that
// run at the same time both see the other one, because neither thread
// lets the other run on its core.

#include <stdatomic.h>
#include <stdio.h>
#include <string.h>

#include <switch.h>

// Starts no service before main. The libnx __appInit starts services that
// the threads do not need.
void __appInit(void) {}

void __appExit(void) {}

static atomic_int running[2];
static atomic_int saw_other[2];

static void print(const char *text) {
    svcOutputDebugString(text, strlen(text));
}

static void worker(void *arg) {
    int me = (int)(uintptr_t)arg;
    atomic_store(&running[me], 1);
    u64 start = armGetSystemTick();
    u64 second = armGetSystemTickFreq();
    while (!atomic_load(&running[1 - me]) && armGetSystemTick() - start < second) {
    }
    atomic_store(&saw_other[me], atomic_load(&running[1 - me]));
}

int main(int argc, char *argv[]) {
    Thread threads[2];
    char text[64];
    for (int i = 0; i < 2; i++) {
        Result rc = threadCreate(&threads[i], worker, (void *)(uintptr_t)i, NULL, 0x10000, 0x2c, i);
        if (R_FAILED(rc)) {
            snprintf(text, sizeof(text), "threadCreate failed: 0x%x", (unsigned)rc);
            print(text);
            return 0;
        }
    }
    for (int i = 0; i < 2; i++)
        threadStart(&threads[i]);
    for (int i = 0; i < 2; i++) {
        threadWaitForExit(&threads[i]);
        threadClose(&threads[i]);
    }
    snprintf(text, sizeof(text), "saw the other thread: %d %d", atomic_load(&saw_other[0]),
             atomic_load(&saw_other[1]));
    print(text);
    return 0;
}
