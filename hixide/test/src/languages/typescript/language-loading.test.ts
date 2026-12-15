/**
 * Tests that the TypeScript language shows its source as plain text until the
 * TypeScript compiler has loaded, starts that load on first use, and colors
 * once the load ends. Every other case that reaches the language lives in
 * another file, because a case here that loaded the compiler first would
 * leave this file's evidence unable to fail.
 */

import { describe, expect, it, makeTempDirSync, removeSync, writeTextFileSync } from "../../../test-support.ts";
import {
  finishGrammarLoads,
  onGrammarLoad,
} from "../../../../src/languages/language.ts";
import type { Line } from "../../../../src/model.ts";
import { plainTextLines } from "../../../../src/languages/plain-text/plain-text.ts";
import { typeScriptLanguage } from "../../../../src/languages/typescript/language.ts";

const SOURCE = "const answer = 42;\n";

/** A colored line holding a string, whose contents an edit can change. */
const QUOTED: Line = {
  text: 'const s = "a";',
  spans: [
    { col: 0, text: "const", cls: "storageKeyword" },
    { col: 5, text: " ", cls: "whitespace" },
    { col: 6, text: "s", cls: "binding" },
    { col: 7, text: " ", cls: "whitespace" },
    { col: 8, text: "=", cls: "operator" },
    { col: 9, text: " ", cls: "whitespace" },
    { col: 10, text: '"a"', cls: "string" },
    { col: 13, text: ";", cls: "punctuation" },
  ],
};

/** A workspace holding one TypeScript file, with the options and the diff
 * maps that name it. */
function workspace() {
  const cwd = makeTempDirSync();
  const fileName = `${cwd}/answer.ts`;
  writeTextFileSync(`${cwd}/deno.json`, "{}");
  writeTextFileSync(fileName, SOURCE);
  return {
    options: { cwd, fileName },
    maps: {
      rootFiles: new Map([[fileName, typeScriptLanguage]]),
      toFile: () => null,
      fromFile: () => null,
    },
    done: () => removeSync(cwd, { recursive: true }),
  };
}

describe("TypeScript language loading", () => {
  it("shows plain text until the compiler loads, and colors after", async () => {
    const plain = plainTextLines(SOURCE);
    const loads: (string | undefined)[] = [];
    const stop = onGrammarLoad((failure) => loads.push(failure));
    const { options, maps, done } = workspace();
    try {
      expect(await finishGrammarLoads()).toBe(false);

      expect(typeScriptLanguage.highlightLines(SOURCE, "answer.ts"))
        .toEqual(plain);
      expect(typeScriptLanguage.parseDocument(SOURCE, "answer.ts").lines)
        .toEqual(plain);
      expect(typeScriptLanguage.createHighlighter(SOURCE, "answer.ts").lines)
        .toEqual(plain);
      expect(
        typeScriptLanguage.highlightDiffLineEditLocally?.(
          QUOTED,
          'const s = "b";',
        ),
      ).toBeNull();
      expect(typeScriptLanguage.createSemantics?.(SOURCE, options))
        .toBeUndefined();
      expect(typeScriptLanguage.createDiffSemantics?.(SOURCE, maps, options))
        .toBeUndefined();

      expect(await finishGrammarLoads()).toBe(true);
      expect(loads).toEqual([undefined]);

      expect(typeScriptLanguage.highlightLines(SOURCE, "answer.ts"))
        .not.toEqual(plain);
      expect(typeScriptLanguage.parseDocument(SOURCE, "answer.ts").lines)
        .not.toEqual(plain);
      expect(typeScriptLanguage.createHighlighter(SOURCE, "answer.ts").lines)
        .not.toEqual(plain);
      expect(
        typeScriptLanguage.highlightDiffLineEditLocally?.(
          QUOTED,
          'const s = "b";',
        ),
      ).not.toBeNull();
      expect(typeScriptLanguage.createSemantics?.(SOURCE, options))
        .toBeDefined();
      expect(typeScriptLanguage.createDiffSemantics?.(SOURCE, maps, options))
        .toBeDefined();
      expect(await finishGrammarLoads()).toBe(false);
      expect(loads).toEqual([undefined]);
    } finally {
      stop();
      done();
    }
  });
});
