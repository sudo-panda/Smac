// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

// A small libnx program. It prints a text with svcOutputDebugString, then
// returns from main, so that libnx returns to the loader.

#include <string.h>

#include <switch.h>

int main(int argc, char *argv[]) {
    static const char text[] = "Hello from libnx";
    svcOutputDebugString(text, strlen(text));
    return 0;
}
