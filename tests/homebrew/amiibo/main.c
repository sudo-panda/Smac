// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

// A libnx program for the tests of amiibo. It initializes nfp:user, lists
// the devices, attaches the activate and deactivate events, starts the
// detection, tries a mount without a tag and a handle of another device,
// and prints "ready". When a tag comes, it prints the tag info and, after a
// mount, the model info and the common info; it makes an application area,
// tries another access ID and a second area, reads the area, writes it
// and flushes it. When the tag goes, it prints the result of GetModelInfo
// and the state of the device.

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

static void check(const char *call, Result rc) {
    if (R_FAILED(rc)) {
        char text[64];
        snprintf(text, sizeof(text), "%s: result 0x%x", call, (unsigned)rc);
        print(text);
        diagAbortWithResult(rc);
    }
}

int main(int argc, char *argv[]) {
    check("initialize", nfpInitialize(NfpServiceType_User));
    NfcDeviceHandle handle;
    s32 total = 0;
    check("list", nfpListDevices(&total, &handle, 1));
    u32 npad = 0;
    check("npad", nfpGetNpadId(&handle, &npad));
    Event activate, deactivate;
    check("activate", nfpAttachActivateEvent(&handle, &activate));
    check("deactivate", nfpAttachDeactivateEvent(&handle, &deactivate));
    check("start", nfpStartDetection(&handle));
    NfpDeviceState state;
    check("state", nfpGetDeviceState(&handle, &state));
    char text[256];
    Result early = nfpMount(&handle, NfpDeviceType_Amiibo, NfpMountTarget_All);
    Result other_type = nfpMount(&handle, (NfpDeviceType)1, NfpMountTarget_All);
    NfcDeviceHandle other = {0};
    other.handle[0] = 5;
    NfpDeviceState other_state;
    Result unknown = nfpGetDeviceState(&other, &other_state);
    snprintf(text, sizeof(text),
        "devices %d, npad %u, state %d; mount without a tag 0x%x, of another type 0x%x, "
        "other device 0x%x",
        (int)total, (unsigned)npad, (int)state, (unsigned)early, (unsigned)other_type,
        (unsigned)unknown);
    print(text);
    print("ready");

    if (R_FAILED(eventWait(&activate, 2000000000))) {
        print("no tag");
        return 0;
    }
    NfpTagInfo tag;
    check("tag info", nfpGetTagInfo(&handle, &tag));
    check("mount", nfpMount(&handle, NfpDeviceType_Amiibo, NfpMountTarget_All));
    NfpModelInfo model;
    check("model info", nfpGetModelInfo(&handle, &model));
    NfpCommonInfo common;
    check("common info", nfpGetCommonInfo(&handle, &common));
    static const char hello[] = "hello";
    static const char world[] = "world!";
    Result created = nfpCreateApplicationArea(&handle, 0xc0ffee, hello, sizeof(hello));
    Result other_id = nfpOpenApplicationArea(&handle, 0x1234);
    Result again = nfpCreateApplicationArea(&handle, 0xc0ffee, hello, sizeof(hello));
    check("open", nfpOpenApplicationArea(&handle, 0xc0ffee));
    char area[0xd8] = {0};
    u32 size = 0;
    check("get area", nfpGetApplicationArea(&handle, area, sizeof(area), &size));
    check("set area", nfpSetApplicationArea(&handle, world, sizeof(world)));
    check("flush", nfpFlush(&handle));
    snprintf(text, sizeof(text),
        "found: uid %02x%02x%02x%02x%02x%02x%02x, length %u, protocol %u, type %u; "
        "character %02x%02x, variant %u, series %u, number %u, figure type %u",
        tag.uid.uid[0], tag.uid.uid[1], tag.uid.uid[2], tag.uid.uid[3], tag.uid.uid[4],
        tag.uid.uid[5], tag.uid.uid[6], (unsigned)tag.uid.uid_length,
        (unsigned)tag.protocol, (unsigned)tag.tag_type, model.character_id[0],
        model.character_id[1], (unsigned)model.character_variant, (unsigned)model.series_id,
        (unsigned)model.numbering_id, (unsigned)model.nfp_type);
    print(text);
    snprintf(text, sizeof(text), "common: date %u-%u-%u, writes %u, version %u, area size %#x",
        (unsigned)common.last_write_date.year, (unsigned)common.last_write_date.month,
        (unsigned)common.last_write_date.day, (unsigned)common.write_counter,
        (unsigned)common.version, (unsigned)common.application_area_size);
    print(text);
    snprintf(text, sizeof(text),
        "area: created 0x%x, other ID 0x%x, again 0x%x, read %#x bytes \"%s\"",
        (unsigned)created, (unsigned)other_id, (unsigned)again, (unsigned)size, area);
    print(text);

    if (R_FAILED(eventWait(&deactivate, 2000000000))) {
        print("not removed");
        return 0;
    }
    Result rc = nfpGetModelInfo(&handle, &model);
    check("state", nfpGetDeviceState(&handle, &state));
    snprintf(text, sizeof(text), "removed: model info 0x%x, state %d", (unsigned)rc,
        (int)state);
    print(text);
    check("stop", nfpStopDetection(&handle));
    nfpExit();
    return 0;
}
