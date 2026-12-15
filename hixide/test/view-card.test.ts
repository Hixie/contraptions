import { assert, assertEquals, test } from "./test-support.ts";
import { parseDocument, SAMPLE } from "./view-helpers.ts";
import { cpLen } from "../src/ansi.ts";
import { buildPeekCard } from "../src/card.ts";
import { findDependencies } from "../src/references.ts";
import type { Document } from "../src/model.ts";

function cardFor(doc: Document, label: string) {
  const node = doc.flatStructure.find((n) => n.label === label)!;
  const card = buildPeekCard(doc, node);
  return { node, card, text: card.info.map((l) => l.text).join("\n") };
}

test("card: variable shows outline and call sites", () => {
  const doc = parseDocument(SAMPLE);
  const { card, text } = cardFor(doc, "__cfLift_1 = lift(…)");
  assert(card.title.includes("__cfLift_1"));
  assert(text.includes("OUTLINE"), "child outline");
  assert(text.includes("USES"), "uses section");
  assert(text.includes("__cfLift_1({"), "shows the call-site context");
});

test("card: functions and closures show a type signature when annotated", () => {
  const doc = parseDocument(`// transformed: /app.ts
function __cfHardenFn(fn: Function): void {
    return;
}
const score = (e: Event, weight?: number): number => weight ?? 0;
const untyped = (a, b) => a + b;`);
  const fn = cardFor(doc, "ƒ __cfHardenFn").text;
  assert(fn.includes("signature"), "function has a signature line");
  assert(fn.includes("(fn: Function) → void"), `typed signature: ${fn}`);

  const score = cardFor(doc, "λ score").text;
  assert(
    score.includes("(e: Event, weight?: number) → number"),
    `closure signature with optional + return: ${score}`,
  );

  // An untyped closure carries no annotations, so it shows no signature line —
  // only the plainer parameter-name view.
  const untyped = cardFor(doc, "λ untyped").text;
  assert(!untyped.includes("signature"), "no signature without type info");
  assert(untyped.includes("params"), "still shows parameter names");
});

test("card: binding shows dependencies", () => {
  const doc = parseDocument(SAMPLE);
  const { text } = cardFor(doc, "myPattern = pattern(…)");
  assert(text.includes("DEPENDS ON"), "dependency section");
  assert(text.includes("__cfLift_1"), "names the dependency");
});

test("card: interface shows its members", () => {
  const doc = parseDocument(SAMPLE);
  const { text } = cardFor(doc, "interface Bar");
  assert(text.includes("MEMBERS") || text.includes("INTERFACE"));
  assert(text.includes("x") && text.includes("number"));
});

test("card: breadcrumb shows the enclosing path", () => {
  const doc = parseDocument(SAMPLE);
  const { text } = cardFor(doc, "λ({ token })");
  assert(text.includes("path"), "has a breadcrumb line");
});

test("card: source is the verbatim node lines", () => {
  const doc = parseDocument(SAMPLE);
  const { node, card } = cardFor(doc, "myPattern = pattern(…)");
  const expected = doc.lines.slice(node.startLine, node.endLine + 1);
  assertEquals(card.source.length, expected.length);
  assertEquals(
    card.source.map((l) => l.text),
    expected.map((l) => l.text),
  );
});

test("card: info lines measure non-BMP glyphs as one display column", () => {
  // The kind glyph `𝑻` is a surrogate pair: its span must advance one column
  // so later spans on the line stay aligned with the cell renderer.
  const doc = parseDocument(SAMPLE);
  const { card } = cardFor(doc, "__cfLift_1 = lift(…)");
  for (const line of card.info) {
    let col = 0;
    for (const span of line.spans) {
      assertEquals(
        span.col,
        col,
        `span col tracks code points in "${line.text}"`,
      );
      col += cpLen(span.text);
    }
  }
});

test("card: every info line reconstructs from its spans", () => {
  const doc = parseDocument(SAMPLE);
  const { card } = cardFor(doc, "__cfLift_1 = lift(…)");
  for (const line of card.info) {
    assertEquals(line.spans.map((s) => s.text).join(""), line.text);
  }
});

test("card: targets reference real card lines and destinations", () => {
  const doc = parseDocument(SAMPLE);
  const { card } = cardFor(doc, "__cfLift_1 = lift(…)");
  assert(card.targets.length > 0, "lift card has selectable targets");
  for (const t of card.targets) {
    // every target points at an existing card line and a real document line
    assert(t.cardLine >= 0 && t.cardLine < card.info.length, "cardLine valid");
    assert(t.destLine >= 0 && t.destLine < doc.lines.length, "destLine valid");
  }
  // a "use" target (no defOffset) points at the call-site line
  const use = card.targets.find((t) => t.defOffset === undefined);
  assert(use, "has a use target");
  assert(
    doc.lines[use!.destLine].text.includes("__cfLift_1("),
    "use target lands on the call site",
  );
});

test("card: dependency targets carry a definition offset", () => {
  const doc = parseDocument(SAMPLE);
  const { card } = cardFor(doc, "myPattern = pattern(…)");
  const dep = card.targets.find((t) => t.defOffset !== undefined);
  assert(dep, "pattern card has a dependency target");
  // the offset resolves to a real declaration node (__cfLift_1)
  const node = doc.flatStructure.find((n) => n.startOffset === dep!.defOffset);
  assert(node, "dependency offset resolves to a node");
});

// A lift with a nested-object input + an object output, plus a call site that
// has no schemas of its own.
const NESTED = `// transformed: /app.ts
const __cfLift_1 = __cfHelpers.lift<{
    page: { rows: { name: string }[] };
    pending: boolean;
}, { contacts: string[]; ok: boolean }>({
    type: "object",
    properties: {
        page: { type: "object", properties: { rows: { type: "array", items: { type: "object", properties: { name: { type: "string" } }, required: ["name"] } } }, required: ["rows"] },
        pending: { type: "boolean" }
    },
    required: ["page"]
} as const satisfies __cfHelpers.JSONSchema, {
    type: "object",
    properties: { contacts: { type: "array", items: { type: "string" } }, ok: { type: "boolean" } },
    required: ["contacts", "ok"]
} as const satisfies __cfHelpers.JSONSchema, (a) => a);
export const test = pattern((__cf_pattern_input) => {
    const r = __cfLift_1({ page, pending }).for("r", true);
    return { contacts: r.key("contacts") };
}, { type: "object" } as const satisfies __cfHelpers.JSONSchema, { type: "object" } as const satisfies __cfHelpers.JSONSchema);`;

test("card: schemas render as TypeScript-like types", () => {
  const doc = parseDocument(NESTED);
  const schemas = doc.flatStructure.filter((n) => n.kind === "schema");
  const inputSchema = schemas[0]!;
  const outputSchema = schemas[1]!;
  const inText = buildPeekCard(doc, inputSchema).info.map((l) => l.text).join(
    "\n",
  );
  // nested object types, optional marker, array-of-object — not JSON shapes
  assert(inText.includes("rows: { name: string }[]"), `nested type: ${inText}`);
  // `pending` is not in `required`, so it is optional; `page` is required
  assert(inText.includes("pending?: boolean"), "optional field marked with ?");
  assert(!inText.includes("page?:"), "required field has no ?");
  assert(!inText.includes('"object"') && !inText.includes("· required:"));
  // output fits inline
  const outText = buildPeekCard(doc, outputSchema).info.map((l) => l.text).join(
    "\n",
  );
  assert(
    outText.includes("{ contacts: string[]; ok: boolean }"),
    `inline output type: ${outText}`,
  );
});

const FETCH = `export const run = () => {
    const url = buildUrl({ token: 1 });
    const page = fetchJson<{
        connections: { name: string }[];
    }>({
        url,
    });
    return { ok: page };
};`;

test("card: dependencies stay within the node's own span", () => {
  const doc = parseDocument(FETCH);
  const fd = doc.flatStructure.find((n) => n.name === "page")!;
  const deps = findDependencies(doc, fd);
  // `url` (a shorthand reference inside the call) is a real dependency...
  assert(deps.some((d) => d.name === "url"), "url is a dependency");
  // ...but `page`, the binding the call initializes on the same line, is not
  assert(!deps.some((d) => d.name === "page"), "page is not a dependency");
});
