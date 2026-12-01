// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

// A libnx program for the transfer memory tests. It creates a transfer
// memory with no permission (libnx tmemCreate, as nvInitialize does) and
// prints the memory info of its pages, tries svcCreateTransferMemory with
// errors, closes the handle, and prints the memory info again.

#include <stdio.h>
#include <string.h>

#include <switch.h>

// Starts nothing before main. The libnx __appInit starts services.
void __appInit(void) {
}

void __appExit(void) {
}

static void print(const char *text) {
    svcOutputDebugString(text, strlen(text));
}

// Prints the memory info of the pages at `address`. Unlocked pages join
// the rest of the heap, so their size is that of the heap.
static void print_info(const char *name, void *address, bool size) {
    MemoryInfo info;
    u32 page_info;
    svcQueryMemory(&info, &page_info, (u64)address);
    char text[128];
    int length = snprintf(text, sizeof(text), "%s:", name);
    if (size)
        length += snprintf(text + length, sizeof(text) - length, " size 0x%llx,", (unsigned long long)info.size);
    snprintf(text + length, sizeof(text) - length, " permission %u, attribute %u",
        (unsigned)info.perm, (unsigned)info.attr);
    print(text);
}

int main(int argc, char *argv[]) {
    TransferMemory memory;
    Result rc = tmemCreate(&memory, 0x4000, Perm_None);
    if (R_FAILED(rc)) {
        char text[64];
        snprintf(text, sizeof(text), "tmemCreate: result 0x%x", (unsigned)rc);
        print(text);
        return 0;
    }
    u8 *source = memory.src_addr;
    print_info("locked", source, true);

    Handle handle;
    Result results[5];
    // Not page aligned.
    results[0] = svcCreateTransferMemory(&handle, source + 1, 0x1000, Perm_R);
    // No size.
    results[1] = svcCreateTransferMemory(&handle, source, 0, Perm_R);
    // Read, write and execute.
    results[2] = svcCreateTransferMemory(&handle, source, 0x1000, Perm_R | Perm_W | Perm_X);
    // Locked already.
    results[3] = svcCreateTransferMemory(&handle, source, 0x1000, Perm_R);
    results[4] = tmemCloseHandle(&memory);
    char text[128];
    int length = snprintf(text, sizeof(text), "results:");
    for (int i = 0; i < 5; i++)
        length += snprintf(text + length, sizeof(text) - length, " 0x%x", (unsigned)results[i]);
    print(text);
    print_info("unlocked", source, false);
    // The pages are read and write again.
    source[0] = 1;
    tmemClose(&memory);
    return 0;
}
