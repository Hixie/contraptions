import {
  assertEquals,
  describe,
  it,
} from "../../test-support.ts";
import {
  codePointWidth,
  unicodeWidth,
} from "../../../src/util/unicode-width.ts";

describe("unicode-width", () => {
  it("assigns width 1 to printable ASCII and width 0 to C0, DEL, and C1 controls", () => {
    for (let cp = 0; cp <= 0x1f; cp++) {
      assertEquals(codePointWidth(cp), 0);
    }
    for (let cp = 0x20; cp <= 0x7e; cp++) {
      assertEquals(codePointWidth(cp), 1);
    }
    for (let cp = 0x7f; cp <= 0x9f; cp++) {
      assertEquals(codePointWidth(cp), 0);
    }
    assertEquals(codePointWidth(0xa0), 1);
  });

  it("distinguishes zero-width, narrow, and wide code points at interval boundaries", () => {
    // Combining Diacritical Marks: U+0300..U+036F have width 0.
    assertEquals(codePointWidth(0x02ff), 1);
    assertEquals(codePointWidth(0x0300), 0);
    assertEquals(codePointWidth(0x036f), 0);
    assertEquals(codePointWidth(0x0370), 1);

    // Hangul Jamo: U+1100..U+115F are wide (2); U+1160..U+11FF are zero-width (0).
    assertEquals(codePointWidth(0x10ff), 1);
    assertEquals(codePointWidth(0x1100), 2);
    assertEquals(codePointWidth(0x115f), 2);
    assertEquals(codePointWidth(0x1160), 0);
    assertEquals(codePointWidth(0x11ff), 0);
    assertEquals(codePointWidth(0x1200), 1);

    // CJK Unified Ideographs: U+4E00..U+A48C are wide (2).
    assertEquals(codePointWidth(0x4dff), 1);
    assertEquals(codePointWidth(0x4e00), 2);

    // BOM and fullwidth ASCII: U+FEFF is 0, U+FF00 is 1, U+FF01..U+FF60 are 2.
    assertEquals(codePointWidth(0xfeff), 0);
    assertEquals(codePointWidth(0xff00), 1);
    assertEquals(codePointWidth(0xff01), 2);
    assertEquals(codePointWidth(0xff60), 2);
    assertEquals(codePointWidth(0xff61), 1);

    // Supplementary-plane emoji (including Unicode 16.0 additions) and variation selectors.
    assertEquals(codePointWidth(0x1f680), 2);
    assertEquals(codePointWidth(0x1fa89), 2);
    assertEquals(codePointWidth(0x1fa8a), 1);
    assertEquals(codePointWidth(0x1fa8f), 2);
    assertEquals(codePointWidth(0x1fabe), 2);
    assertEquals(codePointWidth(0x1fac6), 2);
    assertEquals(codePointWidth(0x1fac7), 1);
    assertEquals(codePointWidth(0x1fadc), 2);
    assertEquals(codePointWidth(0x1fadf), 2);
    assertEquals(codePointWidth(0x1fae9), 2);
    assertEquals(codePointWidth(0x1faea), 1);
    assertEquals(codePointWidth(0xe00ff), 1);
    assertEquals(codePointWidth(0xe0100), 0);
    assertEquals(codePointWidth(0xe01ef), 0);
    assertEquals(codePointWidth(0xe01f0), 1);
  });

  it("sums code point widths across decomposed, CJK, and astral strings", () => {
    assertEquals(unicodeWidth(""), 0);
    assertEquals(unicodeWidth("hello"), 5);
    assertEquals(unicodeWidth("\u0000\u001b\u007f"), 0);
    assertEquals(unicodeWidth("e\u0301"), 1);
    assertEquals(unicodeWidth("ee"), 2);
    assertEquals(unicodeWidth("漢字"), 4);
    assertEquals(unicodeWidth("a漢\u0301🚀b"), 6);
  });
});
