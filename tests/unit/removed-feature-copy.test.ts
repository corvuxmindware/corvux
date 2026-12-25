/**
 * Guard: screens must not promise features that were removed.
 *
 * Embeddings, vector search and RAG were deleted on 2026-06-10; search is
 * keyword (FTS5) only. Six months later the AI Models settings page still
 * listed "embeddings" and the Repair-database dialog still said "AI
 * embeddings will re-build … search/RAG". This scans every source file
 * under src/ (comments stripped): components, but also the shared texts in
 * lib/ and stores/ (welcome note, consent text, toasts), so the wording can't
 * drift back anywhere a screen gets its words from.
 */
import { readdirSync, readFileSync, statSync } from "node:fs";
import { join, relative } from "node:path";
import { describe, expect, it } from "vitest";

const srcDir = join(__dirname, "..", "..", "src");

/** Not scanned: the browser mock and the settings loader in lib/invoke.ts.
 *  They keep the old `embedding_backend` settings key and stub the removed
 *  model commands so old settings files still load. None of it is shown. */
const skip = new Set([join("lib", "invoke.ts")]);

function sourceFiles(dir: string): string[] {
  return readdirSync(dir).flatMap((name) => {
    const full = join(dir, name);
    if (statSync(full).isDirectory()) return sourceFiles(full);
    if (skip.has(relative(srcDir, full))) return [];
    return /\.tsx?$/.test(name) && !name.endsWith(".d.ts") ? [full] : [];
  });
}

/** Source without block, JSX and line comments: roughly what can reach the
 *  screen. Block comments keep their line breaks so line numbers stay right.
 *  A `//` inside a string is cut too, which only narrows the scan. */
function withoutComments(source: string): string {
  return source
    .replace(/\/\*[\s\S]*?\*\//g, (block) => block.replace(/[^\n]/g, ""))
    .replace(/\/\/.*$/gm, "");
}

describe("removed features stay out of the UI text", () => {
  const files = sourceFiles(srcDir);

  it("finds the source files, components and shared texts alike", () => {
    expect(files.length).toBeGreaterThan(100);
    const names = files.map((file) => relative(srcDir, file));
    expect(names).toContain(join("lib", "welcome-note.ts"));
    expect(names).toContain(join("lib", "ai-consent.ts"));
  });

  it("no screen mentions embeddings, vector search or RAG", () => {
    const offenders: string[] = [];
    for (const file of files) {
      const text = withoutComments(readFileSync(file, "utf8"));
      text.split("\n").forEach((line, i) => {
        if (/embedding|vector search|semantic search/i.test(line) || /\bRAG\b/.test(line)) {
          offenders.push(`${relative(srcDir, file)}:${i + 1}: ${line.trim()}`);
        }
      });
    }
    expect(offenders).toEqual([]);
  });
});
