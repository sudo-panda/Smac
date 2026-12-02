// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

// A libnx program for the tests of locks and condition variables. libnx
// takes a free lock in user memory, and calls svcArbitrateLock and
// svcArbitrateUnlock only when threads wait for the lock. Its condition
// variables call svcWaitProcessWideKeyAtomic and svcSignalProcessWideKey.
//
// 1. Four threads, one on each of cores 0 to 3, add 1 to a counter 20000
//    times each, with the lock held for each addition.
// 2. Three threads on cores 1 to 3 wait for a condition variable until a
//    flag is set. The main thread sets the flag and wakes all of them.
// 3. The main thread waits for the condition variable for 1 ms with no
//    signal: TimedOut (0xea01), and it holds the lock again after it.
// 4. The main thread holds the lock while four threads of the priorities
//    0x30, 0x2f, 0x2e and 0x2d wait for it. The lock then holds the handle
//    of the main thread and the wait bit. The kernel gives the lock to the
//    waiter of the highest priority first, so the threads take it in the
//    order 3, 2, 1, 0. At the end the lock is free (0).

#include <stdio.h>
#include <string.h>

#include <switch.h>

// Starts no service before main.
void __appInit(void) {}

void __appExit(void) {}

#define ADDERS 4
#define ROUNDS 20000
#define WAITERS 3
#define HANDOFF 4

static Mutex lock;
static CondVar ready_changed;
// Changed only with the lock held.
static u64 count;
static int ready;
static int woken;
static int order[HANDOFF];
static int taken;

static void print(const char *text) {
    svcOutputDebugString(text, strlen(text));
}

static void add(void *arg) {
    for (int i = 0; i < ROUNDS; i++) {
        mutexLock(&lock);
        count++;
        mutexUnlock(&lock);
    }
}

static void wait_until_ready(void *arg) {
    mutexLock(&lock);
    while (!ready)
        condvarWait(&ready_changed, &lock);
    woken++;
    mutexUnlock(&lock);
}

static void take_in_turn(void *arg) {
    mutexLock(&lock);
    order[taken++] = (int)(uintptr_t)arg;
    mutexUnlock(&lock);
}

// Runs `count` threads of `entry`, the first on core `first_core`, and
// waits until they exit. `before_join` runs after the threads start.
static int run_threads(ThreadFunc entry, int count, int first_core, void (*before_join)(void)) {
    Thread threads[ADDERS];
    char text[64];
    for (int i = 0; i < count; i++) {
        Result rc = threadCreate(&threads[i], entry, NULL, NULL, 0x4000, 0x2c, first_core + i);
        if (R_FAILED(rc)) {
            snprintf(text, sizeof(text), "threadCreate failed: 0x%x", (unsigned)rc);
            print(text);
            return 0;
        }
    }
    for (int i = 0; i < count; i++)
        threadStart(&threads[i]);
    if (before_join)
        before_join();
    for (int i = 0; i < count; i++) {
        threadWaitForExit(&threads[i]);
        threadClose(&threads[i]);
    }
    return 1;
}

static void wake_the_waiters(void) {
    // Give the waiters time to wait.
    svcSleepThread(10000000);
    mutexLock(&lock);
    ready = 1;
    condvarWakeAll(&ready_changed);
    mutexUnlock(&lock);
}

int main(int argc, char *argv[]) {
    mutexInit(&lock);
    condvarInit(&ready_changed);
    if (!run_threads(add, ADDERS, 0, NULL))
        return 0;
    if (!run_threads(wait_until_ready, WAITERS, 1, wake_the_waiters))
        return 0;
    mutexLock(&lock);
    Result timeout = condvarWaitTimeout(&ready_changed, &lock, 1000000);
    int held = mutexIsLockedByCurrentThread(&lock);
    mutexUnlock(&lock);
    char text[96];
    snprintf(text, sizeof(text), "count %llu, woken %d, timeout 0x%x, held %d",
             (unsigned long long)count, woken, (unsigned)timeout, held);
    print(text);

    Thread threads[HANDOFF];
    mutexLock(&lock);
    for (int i = 0; i < HANDOFF; i++) {
        Result rc = threadCreate(&threads[i], take_in_turn, (void *)(uintptr_t)i, NULL, 0x4000,
                                 0x30 - i, 1 + i % 3);
        if (R_FAILED(rc)) {
            snprintf(text, sizeof(text), "threadCreate failed: 0x%x", (unsigned)rc);
            print(text);
            return 0;
        }
        threadStart(&threads[i]);
    }
    // Give the threads time to wait for the lock.
    svcSleepThread(10000000);
    int waiting = lock == (threadGetCurHandle() | 0x40000000);
    mutexUnlock(&lock);
    for (int i = 0; i < HANDOFF; i++) {
        threadWaitForExit(&threads[i]);
        threadClose(&threads[i]);
    }
    snprintf(text, sizeof(text), "order %d %d %d %d, waiting %d, final %u", order[0], order[1],
             order[2], order[3], waiting, (unsigned)lock);
    print(text);
    return 0;
}
