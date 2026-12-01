# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.

"""Makes the six shared fonts of pl:u from open fonts, with fonttools.

build.rs runs this script with python3 -I, after it downloads the fonts
and the fonttools wheel of pins.toml:

    python3 -I shared_fonts.py <fonttools wheel> <downloads> <output>

It writes one TrueType file to <output> for each shared font type:

- standard.ttf: BIZ UDGothic Regular, as it is.
- chinese_simplified.ttf, chinese_traditional.ttf, korean.ttf: Noto Sans
  SC, TC and KR at weight 400, cut to the characters of GB2312, Big5 and
  KS X 1001 (from the codecs of Python) and ASCII, without hinting, so
  that the six fonts fit in the 17 MiB of shared memory.
- extended_chinese_simplified.ttf, nintendo_extended.ttf: BIZ UDGothic
  cut to the space. No open font has the glyphs of these types, and a
  valid font is safer for programs than none.

The files do not change between runs with the same inputs.
"""

import os
import sys

wheel, downloads, output = sys.argv[1:4]
# The wheel is pure Python, so it imports from the file.
sys.path.insert(0, wheel)

from fontTools import subset  # noqa: E402
from fontTools.ttLib import TTFont  # noqa: E402
from fontTools.varLib import instancer  # noqa: E402


def charset(codec, leads, trails):
    """ASCII and each character of the two-byte codes of `codec`."""
    chars = {chr(code) for code in range(0x20, 0x7F)}
    for lead in leads:
        for trail in trails:
            try:
                chars.update(bytes([lead, trail]).decode(codec))
            except UnicodeDecodeError:
                pass
    return "".join(sorted(chars))


def cut(font, text, path):
    """Saves the glyphs of `font` for `text` to `path`."""
    options = subset.Options()
    options.hinting = False
    options.layout_features = ["*"]
    options.name_IDs = ["*"]
    options.notdef_outline = True
    subsetter = subset.Subsetter(options)
    subsetter.populate(text=text)
    subsetter.subset(font)
    font.save(path)


def load(name):
    return TTFont(os.path.join(downloads, name), recalcTimestamp=False)


standard = load("BIZUDGothic-Regular.ttf")
standard.save(os.path.join(output, "standard.ttf"))

TRAILS_BIG5 = list(range(0x40, 0x7F)) + list(range(0xA1, 0xFF))
CJK = [
    ("NotoSansSC-VF.ttf", "chinese_simplified.ttf",
     charset("gb2312", range(0xA1, 0xF8), range(0xA1, 0xFF))),
    ("NotoSansTC-VF.ttf", "chinese_traditional.ttf",
     charset("big5", range(0xA1, 0xFA), TRAILS_BIG5)),
    ("NotoSansKR-VF.ttf", "korean.ttf",
     charset("euc_kr", range(0xA1, 0xFF), range(0xA1, 0xFF))),
]
for source, target, text in CJK:
    font = instancer.instantiateVariableFont(load(source), {"wght": 400})
    cut(font, text, os.path.join(output, target))

for target in ["extended_chinese_simplified.ttf", "nintendo_extended.ttf"]:
    cut(load("BIZUDGothic-Regular.ttf"), " ", os.path.join(output, target))
