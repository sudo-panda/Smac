// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

// A libnx program for the shared memory tests. It gets a copy handle to
// the shared memory of the test service "smac:t" (command 2), maps it
// with shmemMap and prints the text at its start. Then it tries
// svcMapSharedMemory and svcUnmapSharedMemory with errors, and prints the
// Result code of each call.

#include <stdio.h>
#include <string.h>

#include <switch.h>

// The size of the shared memory of smac:t.
#define SIZE 0x8000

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

// An address of SIZE free bytes, as shmemMap finds one.
static void *free_address(void) {
    virtmemLock();
    void *address = virtmemFindAslr(SIZE, 0x1000);
    virtmemUnlock();
    return address;
}

int main(int argc, char *argv[]) {
    Service test;
    Result rc = smGetService(&test, "smac:t");
    if (R_FAILED(rc)) {
        print("smGetService failed");
        return 0;
    }
    Handle handle = INVALID_HANDLE;
    rc = serviceDispatch(&test, 2,
        .out_handle_attrs = { SfOutHandleAttr_HipcCopy },
        .out_handles = &handle,
    );
    if (R_FAILED(rc)) {
        print("command 2 failed");
        return 0;
    }
    SharedMemory shared;
    shmemLoadRemote(&shared, handle, SIZE, Perm_R);
    rc = shmemMap(&shared);
    if (R_FAILED(rc)) {
        print("shmemMap failed");
        return 0;
    }
    char *mapped = shmemGetAddr(&shared);
    print(mapped);

    u64 heap = 0;
    svcGetInfo(&heap, InfoType_HeapRegionAddress, CUR_PROCESS_HANDLE, 0);
    Result results[9];
    // The pages are mapped already.
    results[0] = svcMapSharedMemory(handle, mapped, SIZE, Perm_R);
    // Another size than the shared memory.
    results[1] = svcMapSharedMemory(handle, free_address(), SIZE / 2, Perm_R);
    // Another permission than read.
    results[2] = svcMapSharedMemory(handle, free_address(), SIZE, Perm_Rw);
    // In the heap region.
    results[3] = svcMapSharedMemory(handle, (void *)heap, SIZE, Perm_R);
    // At 64 MiB, below the ASLR region.
    results[4] = svcMapSharedMemory(handle, (void *)0x4000000, SIZE, Perm_R);
    // Not a handle.
    results[5] = svcMapSharedMemory(INVALID_HANDLE, free_address(), SIZE, Perm_R);
    results[6] = shmemUnmap(&shared);
    // The pages are not mapped now.
    results[7] = svcUnmapSharedMemory(handle, mapped, SIZE);
    results[8] = svcCloseHandle(handle);
    char text[128];
    int length = snprintf(text, sizeof(text), "results:");
    for (int i = 0; i < 9; i++)
        length += snprintf(text + length, sizeof(text) - length, " 0x%x", (unsigned)results[i]);
    print(text);
    serviceClose(&test);
    return 0;
}
