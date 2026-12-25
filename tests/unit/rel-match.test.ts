import { describe, expect, it } from "vitest";
import { matchesRel, relMatcher } from "../../src/app/rel-match";

// "café" with one precomposed character (NFC) and with e + combining acute (NFD).
const NFC = "caf\u00e9.md";
const NFD = "cafe\u0301.md";

describe("matchesRel", () => {
  it("matches a plain relative path and an absolute path ending in it", () => {
    expect(matchesRel("notes/a.md", "notes/a.md")).toBe(true);
    expect(matchesRel("C:\\roost\\notes\\a.md", "notes\\a.md")).toBe(true);
    expect(matchesRel("/home/u/roost/notes/a.md", "notes/a.md")).toBe(true);
  });

  it("does not match a different note or a partial file name", () => {
    expect(matchesRel("notes/a.md", "notes/b.md")).toBe(false);
    expect(matchesRel("notes/xa.md", "a.md")).toBe(false);
  });

  it("decodes a SAF tree URI once", () => {
    expect(matchesRel("content://tree/Corvux%2Ffoo.md", "Corvux/foo.md")).toBe(true);
  });

  it("does not throw on a malformed URI", () => {
    expect(matchesRel("100%.md", "100%.md")).toBe(true);
  });

  // Review 2026-12-13 finding 3: the engine's note identity is NFC, but a file can
  // sit on disk (and in a tab / the file tree) under the decomposed spelling.
  it("matches the decomposed spelling against the composed one, both ways", () => {
    expect(matchesRel(NFD, NFC)).toBe(true);
    expect(matchesRel(NFC, NFD)).toBe(true);
    expect(matchesRel(`/roost/${NFD}`, NFC)).toBe(true);
    expect(matchesRel(`C:\\roost\\${NFD}`, NFC)).toBe(true);
    expect(matchesRel(`content://tree/${encodeURIComponent(`Corvux/${NFD}`)}`, `Corvux/${NFC}`)).toBe(true);
  });

  it("still tells two different accented names apart", () => {
    expect(matchesRel("cafe\u0301.md", "caf\u00e8.md")).toBe(false);
  });

  // Audit 2026-12-13 (L2): with both spellings in the tree, the exact matcher must pick
  // the very file an event names, and the NFC matcher is only the fallback.
  it("an exact matcher tells the two spellings apart, the NFC one does not", () => {
    const exact = relMatcher(NFD, true);
    expect(exact(`/roost/${NFD}`)).toBe(true);
    expect(exact(`/roost/${NFC}`)).toBe(false);
    const loose = relMatcher(NFD);
    expect(loose(`/roost/${NFC}`)).toBe(true);
  });
});
