/**
 * Does a candidate path (tab path / file-tree entry — absolute or SAF
 * tree-uri form) refer to the same note as the roost-relative path `rel`
 * that the sync engine, the index watcher or a note event emits?
 *
 * Suffix-match handles desktop; SAF URIs are URL-encoded (`%2FCorvux%2Ffoo.md`)
 * so the candidate is also tried decoded once.
 *
 * Both sides are compared in Unicode NFC. The sync engine's note identity is
 * the NFC form of the path (review 2026-12-13, finding 3), while a file can sit
 * on disk, and so in the file tree or a tab, under the decomposed spelling
 * (`e` + combining accent) on NTFS / Linux / APFS. Comparing raw strings
 * made a peer edit or delete of such a note miss its open tab and its index
 * entry.
 */
export function matchesRel(candidateRaw: string, relRaw: string): boolean {
  return relMatcher(relRaw)(candidateRaw);
}

/**
 * A matcher for one roost-relative path, with the work that depends only on `rel`
 * done once (a file tree can hold tens of thousands of rows). `exact` skips the
 * NFC folding: used to prefer the very file an event names when both spellings
 * of a name exist on disk (the decomposed twin must not resolve to the composed
 * one, or its cleanup would hit a live note).
 */
export function relMatcher(relRaw: string, exact = false): (candidateRaw: string) => boolean {
  const norm = (s: string) => (exact ? s : s.normalize("NFC"));
  const rel = norm(relRaw);
  return (candidateRaw: string): boolean => {
    const candidate = norm(candidateRaw);
    let decoded = candidate;
    try {
      decoded = norm(decodeURIComponent(candidateRaw));
    } catch {
      // Not URI-encoded (or malformed) — fall through to the raw form.
    }
    return (
      candidate === rel ||
      decoded === rel ||
      candidate.endsWith(`/${rel}`) ||
      candidate.endsWith(`\\${rel}`) ||
      decoded.endsWith(`/${rel}`) ||
      decoded.endsWith(`\\${rel}`)
    );
  };
}
