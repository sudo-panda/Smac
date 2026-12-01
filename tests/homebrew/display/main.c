// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

// A libnx program for the vi tests. It opens the default display, creates
// a stray layer and its window, and makes a framebuffer of two 1280 by 720
// RGBA buffers with a linear buffer, as a libnx framebuffer program does.
// It draws a fixed pattern into four frames and queues them. Then it
// waits 100 ms, so the compositor can show the last frames, and closes
// everything.

#include <stdio.h>
#include <string.h>

#include <switch.h>

#define WIDTH 1280
#define HEIGHT 720
#define FRAMES 4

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

// The pixel of frame `frame` at (x, y): red is the low byte of x, green
// the low byte of y, and blue has the high bits of x (bits 0 to 2), of y
// (bits 3 and 4) and the frame (bits 5 and 6). Alpha is 255. The bytes
// are red, green, blue and alpha in memory.
static u32 pattern(u32 x, u32 y, u32 frame) {
    u32 blue = (x >> 8) | (y >> 8) << 3 | frame << 5;
    return (x & 0xff) | (y & 0xff) << 8 | blue << 16 | 0xffu << 24;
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
    rc = framebufferCreate(&framebuffer, &window, WIDTH, HEIGHT, PIXEL_FORMAT_RGBA_8888, 2);
    if (R_SUCCEEDED(rc))
        rc = framebufferMakeLinear(&framebuffer);
    snprintf(text, sizeof(text), "framebuffer: result 0x%x", (unsigned)rc);
    print(text);
    if (R_FAILED(rc))
        return 0;
    for (u32 frame = 0; frame < FRAMES; frame++) {
        // With both buffers queued, this waits until the compositor
        // releases one.
        u32 stride;
        u32 *pixels = framebufferBegin(&framebuffer, &stride);
        for (u32 y = 0; y < HEIGHT; y++)
            for (u32 x = 0; x < WIDTH; x++)
                pixels[y * stride / 4 + x] = pattern(x, y, frame);
        // framebufferEnd stops the program if the queue fails.
        framebufferEnd(&framebuffer);
        snprintf(text, sizeof(text), "frame %u queued", (unsigned)frame);
        print(text);
    }
    svcSleepThread(100000000);

    framebufferClose(&framebuffer);
    nwindowClose(&window);
    viCloseLayer(&layer);
    viCloseDisplay(&display);
    viExit();
    print("closed");
    return 0;
}
