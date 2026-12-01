// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

// A libnx program for the vi tests. It opens the default display, creates
// a stray layer and its window, and makes a framebuffer of two 64 by 32
// RGBA buffers, as a libnx framebuffer program does. It draws and queues
// two frames. With both buffers queued and no consumer, a third dequeue
// would block. Then it closes everything.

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
    char text[128];
    ViDisplay display;
    ViLayer layer;
    NWindow window;
    Result rc = viInitialize(ViServiceType_Application);
    if (R_SUCCEEDED(rc))
        rc = viOpenDefaultDisplay(&display);
    if (R_SUCCEEDED(rc))
        rc = viCreateLayer(&display, &layer);
    if (R_SUCCEEDED(rc))
        rc = viSetLayerScalingMode(&layer, ViScalingMode_FitToLayer);
    if (R_SUCCEEDED(rc))
        rc = nwindowCreateFromLayer(&window, &layer);
    snprintf(text, sizeof(text), "window: result 0x%x, display %u, layer %u, binder %d",
        (unsigned)rc, (unsigned)display.display_id, (unsigned)layer.layer_id,
        (int)layer.igbp_binder_obj_id);
    print(text);
    if (R_FAILED(rc))
        return 0;

    Framebuffer framebuffer;
    rc = framebufferCreate(&framebuffer, &window, 64, 32, PIXEL_FORMAT_RGBA_8888, 2);
    snprintf(text, sizeof(text), "framebuffer: result 0x%x", (unsigned)rc);
    print(text);
    if (R_FAILED(rc))
        return 0;
    for (int frame = 0; frame < 2; frame++) {
        u32 stride;
        u32 *pixels = framebufferBegin(&framebuffer, &stride);
        for (u32 y = 0; y < 32; y++)
            for (u32 x = 0; x < 64; x++)
                pixels[y * stride / 4 + x] = 0xff000000 | frame;
        // framebufferEnd stops the program if the queue fails.
        framebufferEnd(&framebuffer);
        snprintf(text, sizeof(text), "frame %d queued", frame);
        print(text);
    }
    s32 slot = -1;
    rc = bqDequeueBuffer(&window.bq, true, 64, 32, PIXEL_FORMAT_RGBA_8888, window.usage,
        &slot, NULL);
    snprintf(text, sizeof(text), "third dequeue: result 0x%x", (unsigned)rc);
    print(text);

    framebufferClose(&framebuffer);
    nwindowClose(&window);
    viCloseLayer(&layer);
    viCloseDisplay(&display);
    viExit();
    print("closed");
    return 0;
}
