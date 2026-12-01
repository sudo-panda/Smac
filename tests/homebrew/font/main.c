// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

// A libnx program for the shared font tests. plInitialize maps the shared
// memory of pl:u. The program prints the offset and size of each shared
// font and the first word of its header, then draws one glyph of the
// Standard font with stb_truetype and prints it, one line for each row:
// '#' for a pixel of 128 or more, '.' for the others.

#include <stdio.h>
#include <string.h>

#include <switch.h>

// stb_truetype.h (https://github.com/nothings/stb, MIT or public domain,
// see the end of the file) is a third-party file, used only by this test.
#define STB_TRUETYPE_IMPLEMENTATION
#define STBTT_STATIC
#pragma GCC diagnostic push
#pragma GCC diagnostic ignored "-Wunused-function"
#include "stb_truetype.h"
#pragma GCC diagnostic pop

// The glyph: HIRAGANA LETTER A, at 16 pixels.
#define CODEPOINT 0x3042
#define PIXEL_HEIGHT 16

// Starts only sm: and pl:u before main. The libnx __appInit also starts
// other services.
void __appInit(void) {
    Result rc = smInitialize();
    if (R_FAILED(rc))
        diagAbortWithResult(rc);
    rc = plInitialize(PlServiceType_User);
    if (R_FAILED(rc))
        diagAbortWithResult(rc);
}

void __appExit(void) {
    plExit();
    smExit();
}

static void print(const char *text) {
    svcOutputDebugString(text, strlen(text));
}

int main(int argc, char *argv[]) {
    char text[128];
    for (int type = 0; type < PlSharedFontType_Total; type++) {
        PlFontData font;
        Result rc = plGetSharedFontByType(&font, type);
        const u8 *header = (const u8 *)font.address - 8;
        snprintf(text, sizeof(text), "font %d: result 0x%x, offset 0x%x, size 0x%x, header %02x%02x%02x%02x",
            type, (unsigned)rc, (unsigned)font.offset, (unsigned)font.size,
            header[0], header[1], header[2], header[3]);
        print(text);
    }

    PlFontData font;
    plGetSharedFontByType(&font, PlSharedFontType_Standard);
    stbtt_fontinfo info;
    if (!stbtt_InitFont(&info, font.address, 0)) {
        print("stbtt_InitFont failed");
        return 0;
    }
    float scale = stbtt_ScaleForPixelHeight(&info, PIXEL_HEIGHT);
    int width = 0, height = 0;
    unsigned char *bitmap = stbtt_GetCodepointBitmap(&info, 0, scale, CODEPOINT, &width, &height, 0, 0);
    snprintf(text, sizeof(text), "glyph U+%04X: %dx%d", CODEPOINT, width, height);
    print(text);
    for (int y = 0; y < height && width < (int)sizeof(text); y++) {
        for (int x = 0; x < width; x++)
            text[x] = bitmap[y * width + x] >= 128 ? '#' : '.';
        text[width] = '\0';
        print(text);
    }
    stbtt_FreeBitmap(bitmap, NULL);
    return 0;
}
