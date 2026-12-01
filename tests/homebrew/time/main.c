// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

// A libnx program for the time tests. timeInitialize gets the clocks and
// the time zone service from time:u and maps the shared memory of the
// clocks. The program prints the current time, converts a fixed UTC time
// to America/New_York and UTC, and prints the Result for a location name
// with no zone.

#include <stdio.h>
#include <string.h>

#include <switch.h>

// Starts only sm: and the time services before main. The libnx __appInit
// also starts other services.
void __appInit(void) {
    Result rc = smInitialize();
    if (R_FAILED(rc))
        diagAbortWithResult(rc);
    rc = timeInitialize();
    if (R_FAILED(rc))
        diagAbortWithResult(rc);
}

void __appExit(void) {
    timeExit();
    smExit();
}

static void print(const char *text) {
    svcOutputDebugString(text, strlen(text));
}

static void print_calendar(Result rc, const TimeCalendarTime *time, const TimeCalendarAdditionalInfo *info) {
    char text[128];
    if (R_FAILED(rc)) {
        snprintf(text, sizeof(text), "result 0x%x", (unsigned)rc);
    } else {
        snprintf(text, sizeof(text), "%04u-%02u-%02u %02u:%02u:%02u %s %d wday=%u yday=%u dst=%u",
            time->year, time->month, time->day, time->hour, time->minute, time->second,
            info->timezoneName, (int)info->offset, (unsigned)info->wday, (unsigned)info->yday,
            (unsigned)info->DST);
    }
    print(text);
}

int main(int argc, char *argv[]) {
    char text[128];
    u64 now = 0;
    Result rc = timeGetCurrentTime(TimeType_UserSystemClock, &now);
    snprintf(text, sizeof(text), "now: result 0x%x, %llu", (unsigned)rc, (unsigned long long)now);
    print(text);

    // 2024-07-01T12:00:00Z.
    u64 fixed = 1719835200;
    TimeLocationName name = {0};
    strcpy(name.name, "America/New_York");
    static TimeZoneRule rule;
    TimeCalendarTime time;
    TimeCalendarAdditionalInfo info;
    rc = timeLoadTimeZoneRule(&name, &rule);
    if (R_SUCCEEDED(rc))
        rc = timeToCalendarTime(&rule, fixed, &time, &info);
    print_calendar(rc, &time, &info);

    rc = timeGetDeviceLocationName(&name);
    snprintf(text, sizeof(text), "device: result 0x%x, %s", (unsigned)rc, name.name);
    print(text);
    rc = timeToCalendarTimeWithMyRule(fixed, &time, &info);
    print_calendar(rc, &time, &info);

    strcpy(name.name, "Nowhere/Town");
    rc = timeLoadTimeZoneRule(&name, &rule);
    snprintf(text, sizeof(text), "Nowhere/Town: result 0x%x", (unsigned)rc);
    print(text);
    return 0;
}
