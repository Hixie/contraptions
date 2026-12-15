import { describe, expect, it } from "../../../test-support.ts";
import { readdirSync } from "node:fs";
import { join } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

import { treeSitterGrammars } from "../../../../src/languages/treesitter/grammars.ts";

/** Whether a module export has the shape of a Tree-sitter grammar. */
function isGrammar(value: unknown): boolean {
  return typeof value === "object" && value !== null &&
    typeof Reflect.get(value, "wasmUrl") === "function" &&
    typeof Reflect.get(value, "highlightQuery") === "string";
}

describe("treeSitterGrammars", () => {
  it("lists every grammar a language module exports, once", async () => {
    const languages = fileURLToPath(
      new URL("../../../../src/languages", import.meta.url),
    );
    const exported = new Set<unknown>();
    for (
      const entry of readdirSync(languages, {
        recursive: true,
        withFileTypes: true,
      })
    ) {
      if (!entry.isFile() || !entry.name.endsWith(".ts")) continue;
      const fullPath = join(entry.parentPath, entry.name);
      const module = await import(pathToFileURL(fullPath).href);
      for (const value of Object.values(module)) {
        if (isGrammar(value)) exported.add(value);
      }
    }

    expect(exported.size).toBeGreaterThan(0);
    expect(treeSitterGrammars.length).toBe(new Set(treeSitterGrammars).size);
    expect(new Set(treeSitterGrammars)).toEqual(exported);
  });
});
