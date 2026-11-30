// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

// A libnx program for the service tests. It gets a session to the test
// service "smac:t" from sm:, sends command 0 (add one) and prints the
// answer, then sends command 1, which the test service does not have.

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

int main(int argc, char *argv[]) {
    Service test;
    Result rc = smGetService(&test, "smac:t");
    if (R_FAILED(rc)) {
        print("smGetService failed");
        return 0;
    }
    u32 in = 41;
    u32 out = 0;
    rc = serviceDispatchInOut(&test, 0, in, out);
    char text[64];
    snprintf(text, sizeof(text), "command 0: result 0x%x, output %u", (unsigned)rc, (unsigned)out);
    print(text);
    serviceDispatch(&test, 1);
    print("command 1 returned");
    serviceClose(&test);
    return 0;
}
