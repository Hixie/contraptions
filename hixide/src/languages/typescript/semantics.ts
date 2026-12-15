/**
 * Optional semantic layer for `hixide`: a TypeScript {@link ts.LanguageService}
 * built over the source text, used to answer "what type is this?" and "where is
 * this defined?".
 *
 * Everything here is best-effort and isolated: construction is cheap (the heavy
 * program is built lazily on the first query, or in a worker once the service
 * prewarms), every query is wrapped so a failure degrades to `null`, and when
 * imports cannot be resolved the pager simply shows no semantic info. The pure
 * parser remains the authoritative, dependency-free path for everything else.
 */

import { readFileSync, realpathSync, statSync } from "node:fs";
import { dirname, isAbsolute, join, relative } from "node:path";
import { fileURLToPath } from "node:url";
import { Worker } from "node:worker_threads";

import ts from "typescript";

import { cpLen } from "../../ansi.ts";
import type { DiffMaps } from "../../diffdoc.ts";
import type { Line } from "../../model.ts";
import { isObjectNotArray } from "../../util/types.ts";
import type {
  DefTarget,
  Semantics,
  SemanticsOptions as Options,
} from "../language.ts";
import {
  decodeLanguageInput,
  languageForFile,
  readOnlyReasonFor,
} from "../language.ts";
import {
  type DefinitionSite,
  type LocalProgram,
  type ProgramQueries,
  type WorkerProgram,
  workerProgram,
} from "./programchannel.ts";

export interface VirtualFile {
  /** Virtual file name (the viewed path, or `"source.tsx"`). */
  readonly name: string;
  readonly text: string;
}

/**
 * Build a semantic service over `text`. Returns a service whose queries are
 * always safe to call; returns `undefined` only when even the lightweight setup
 * is impossible. The TypeScript program is not built until the first query,
 * or until `prewarm` starts building it in a worker.
 */
export function createSemantics(
  text: string,
  options: Options,
): Semantics | undefined {
  const virtualFile: VirtualFile = {
    name: options.fileName ?? "source.tsx",
    text,
  };

  const { importMap, root } = safe(() => discoverConfig(options.cwd)) ??
    { importMap: {}, root: options.cwd };
  const libDir = safe(() => defaultLibDir());
  const program = programBackend({
    virtualFile,
    importMap,
    libDir,
    cwd: options.cwd,
    root,
    realRoots: [],
  });
  return buildSemanticsService(
    program,
    root,
    libDir,
    text,
    (o) =>
      o >= 0 && o < text.length ? { path: virtualFile.name, offset: o } : null,
    (fileName, start) => fileName === virtualFile.name ? start : null,
  );
}

/**
 * Build a semantic service for a DIFF view: each query is answered from the
 * real, current workspace file whose hunk holds the offset, and what that file
 * imports, and every query translates diff-text offsets to file offsets (and
 * back) through {@link DiffMaps}. So "what type is this?" and "where is this
 * defined?" are answered against the workspace as it is now — not the old side
 * of the diff.
 */
export function createDiffSemantics(
  diffText: string,
  maps: DiffMaps,
  options: Options,
): Semantics | undefined {
  const { importMap, root } = safe(() => discoverConfig(options.cwd)) ??
    { importMap: {}, root: options.cwd };
  const diffFiles = [...maps.rootFiles.keys()].filter((p) => within(p, root));
  if (diffFiles.length === 0) return undefined;
  const libDir = safe(() => defaultLibDir());
  const program = programBackend({
    importMap,
    libDir,
    cwd: options.cwd,
    root,
    realRoots: diffFiles,
  });
  return buildSemanticsService(
    program,
    root,
    libDir,
    diffText,
    maps.toFile,
    maps.fromFile,
  );
}

function buildSemanticsService(
  program: ProgramQueries & { prewarm(): void; dispose(): void },
  root: string,
  libDir: string | undefined,
  sourceText: string,
  locate: (offset: number) => { path: string; offset: number } | null,
  toBlobOffset: (fileName: string, fileOffset: number) => number | null,
): Semantics {
  // Memoize resolutions and real-file reads: the info card resolves the same
  // offsets repeatedly (a symbol appears in both "depends on" and "defined
  // elsewhere"), and many external defs land in the same large file.
  const defCache = new Map<number, DefTarget[]>();
  const realFiles = new Map<string, string | undefined>();
  const readReal = (path: string): string | undefined => {
    if (realFiles.has(path)) return realFiles.get(path);
    const isLib = libDir !== undefined && within(path, libDir);
    const content = !isLib && within(path, root)
      ? safe(() => readSourceFile(path))
      : undefined;
    realFiles.set(path, content);
    return content;
  };
  return {
    prewarm: program.prewarm,
    dispose: program.dispose,
    typeAt: (offset) => typeQuery(program, locate, offset),
    definitionOf(offset): DefTarget[] {
      const cached = defCache.get(offset);
      if (cached) return cached;
      let out: DefTarget[] = [];
      try {
        const at = locate(offset);
        if (at) {
          for (const d of program.definitionsAt(at.path, at.offset)) {
            const blobOffset = toBlobOffset(d.fileName, d.textSpan.start);
            if (blobOffset !== null) {
              out.push({
                name: d.name,
                blobOffset,
                ...lineAndPreview(sourceText, blobOffset),
              });
              continue;
            }
            const content = readReal(d.fileName);
            if (content === undefined) continue;
            out.push({
              name: d.name,
              filePath: d.fileName,
              fileOffset: d.textSpan.start,
              ...lineAndPreview(content, d.textSpan.start),
            });
          }
        }
      } catch {
        out = [];
      }
      defCache.set(offset, out);
      return out;
    },
    fileLines(filePath): readonly Line[] | null {
      try {
        const content = readReal(filePath);
        return content === undefined
          ? null
          : languageForFile(filePath).parseDocument(content, filePath).lines;
      } catch {
        return null;
      }
    },
  };
}

function definitionsAtPosition(
  service: ts.LanguageService,
  program: ts.Program,
  fileName: string,
  offset: number,
): readonly DefinitionSite[] {
  const direct = service.getDefinitionAtPosition(fileName, offset) ?? [];
  if (direct.length > 0) return direct;
  return signedNumericElementDefinitions(program, fileName, offset);
}

/** Resolve signed numeric element keys through the receiver's property symbol. */
function signedNumericElementDefinitions(
  program: ts.Program,
  fileName: string,
  offset: number,
): DefinitionSite[] {
  const source = program.getSourceFile(fileName);
  if (!source) return [];
  let current: ts.Node | undefined = deepestNodeAt(source, offset);
  while (current && !ts.isElementAccessExpression(current)) {
    current = current.parent;
  }
  if (!current) return [];
  const argument = current.argumentExpression;
  if (
    !argument || !ts.isPrefixUnaryExpression(argument) ||
    !ts.isNumericLiteral(argument.operand) ||
    (argument.operator !== ts.SyntaxKind.PlusToken &&
      argument.operator !== ts.SyntaxKind.MinusToken)
  ) {
    return [];
  }
  const magnitude = Number(argument.operand.text);
  if (!Number.isFinite(magnitude)) return [];
  const value = argument.operator === ts.SyntaxKind.MinusToken
    ? -magnitude
    : magnitude;
  const checker = program.getTypeChecker();
  const receiver = checker.getNonNullableType(
    checker.getTypeAtLocation(current.expression),
  );
  const symbol = checker.getPropertyOfType(receiver, String(value));
  if (!symbol) return [];
  return (symbol.declarations ?? []).map((declaration) => ({
    name: symbol.getName(),
    fileName: declaration.getSourceFile().fileName,
    textSpan: {
      start: declaration.getStart(),
      length: declaration.getWidth(),
    },
  }));
}

function deepestNodeAt(source: ts.SourceFile, offset: number): ts.Node {
  let found: ts.Node = source;
  const visit = (node: ts.Node): void => {
    if (offset < node.getFullStart() || offset >= node.getEnd()) return;
    found = node;
    node.forEachChild(visit);
  };
  visit(source);
  return found;
}

/** The cleaned type string of the node at `local` in `fileName`, or null. */
function typeStringAt(
  program: ts.Program,
  fileName: string,
  local: number,
): string | null {
  const sf = program.getSourceFile(fileName);
  if (!sf) return null;
  const node = nodeAt(sf, local);
  if (!node) return null;
  const checker = program.getTypeChecker();
  const type = checker.getTypeAtLocation(node);
  // No `UseFullyQualifiedType`: it prefixes names with `import("/abs/path")`,
  // which is noise in a one-line card. The enclosing node lets the checker
  // pick a readable name.
  const str = checker.typeToString(
    type,
    node,
    ts.TypeFormatFlags.NoTruncation,
  );
  return usefulType(str);
}

/** 0-based line and a trimmed, clamped preview of the line holding `offset`. */
function lineAndPreview(
  content: string,
  offset: number,
): { line: number; col: number; preview: string } {
  const clamped = Math.max(0, Math.min(offset, content.length));
  let line = 0;
  for (let i = 0; i < clamped; i++) if (content[i] === "\n") line++;
  const start = content.lastIndexOf("\n", clamped - 1) + 1;
  let end = content.indexOf("\n", clamped);
  if (end < 0) end = content.length;
  const preview = content.slice(start, end).trim();
  return {
    line,
    col: cpLen(content.slice(start, clamped)),
    preview: preview.length > 72 ? `${preview.slice(0, 71)}…` : preview,
  };
}

//
// compiler host
//

function makeHost(
  virtualFile: VirtualFile | undefined,
  importMap: Readonly<Record<string, string>>,
  libDir: string | undefined,
  cwd: string,
  readRoot: string,
  /** The real on-disk file that is a program root besides the virtual file, if
   * any, asked for each time the service brings its program up to date. */
  realRoot: () => string | undefined = () => undefined,
): ts.LanguageServiceHost {
  const fileCache = new Map<string, string | undefined>();

  // A real-file read is allowed only within the workspace root or the bundled
  // TypeScript lib directory. The pager runs under broad `--allow-read`, so this
  // keeps a crafted file from naming arbitrary files via its import specifiers.
  const readable = (path: string): boolean =>
    within(path, readRoot) || (libDir !== undefined && within(path, libDir));

  const readReal = (path: string): string | undefined => {
    if (fileCache.has(path)) return fileCache.get(path);
    let content: string | undefined;
    if (readable(path)) {
      try {
        content = readSourceFile(path);
      } catch {
        content = undefined;
      }
    }
    fileCache.set(path, content);
    return content;
  };
  const getText = (name: string): string | undefined => {
    if (virtualFile !== undefined && name === virtualFile.name) {
      return virtualFile.text;
    }
    return readReal(name);
  };

  const resolve = (spec: string, containing: string): string | undefined => {
    if (virtualFile !== undefined && spec === virtualFile.name) return spec;
    const mapped = mapSpecifier(spec, importMap);
    if (mapped) return within(mapped, readRoot) ? mapped : undefined;
    let candidate: string | undefined;
    if (spec.startsWith("./") || spec.startsWith("../")) {
      candidate = resolveRelative(join(dirname(containing), spec));
    } else if (isAbsolute(spec)) {
      candidate = resolveRelative(spec);
    }
    // Real files must sit inside the workspace.
    return candidate && within(candidate, readRoot) ? candidate : undefined;
  };

  const compilerOptions: ts.CompilerOptions = {
    // Program roots include scripts whose names carry no TypeScript extension,
    // such as a `#!/usr/bin/env -S deno run` script named `tool`, which the
    // compiler reads as TypeScript.
    allowNonTsExtensions: true,
    allowJs: true,
    checkJs: false,
    target: ts.ScriptTarget.ES2023,
    module: ts.ModuleKind.ESNext,
    moduleResolution: ts.ModuleResolutionKind.Bundler,
    allowImportingTsExtensions: true,
    skipLibCheck: true,
    skipDefaultLibCheck: true,
    noEmit: true,
    noLib: libDir === undefined,
    strict: false,
  };

  return {
    getScriptFileNames: () => {
      const names = virtualFile === undefined ? [] : [virtualFile.name];
      const real = realRoot();
      return real === undefined ? names : [...names, real];
    },
    getScriptVersion: () => "1",
    getScriptSnapshot: (name) => {
      const t = getText(name);
      return t === undefined ? undefined : ts.ScriptSnapshot.fromString(t);
    },
    getCurrentDirectory: () => cwd,
    getCompilationSettings: () => compilerOptions,
    getDefaultLibFileName: (opts) =>
      libDir ? join(libDir, ts.getDefaultLibFileName(opts)) : "lib.d.ts",
    fileExists: (name) =>
      (virtualFile !== undefined && name === virtualFile.name) ||
      getText(name) !== undefined,
    readFile: (name) => getText(name),
    directoryExists: (dir) => {
      try {
        return statSync(dir).isDirectory();
      } catch {
        return false;
      }
    },
    getDirectories: () => [],
    resolveModuleNameLiterals: (literals, containing) =>
      literals.map((literal) => {
        const target = resolve(literal.text, containing);
        if (!target) return { resolvedModule: undefined };
        return {
          resolvedModule: {
            resolvedFileName: target,
            extension: extensionOf(target),
            isExternalLibraryImport: false,
          },
        };
      }),
  };
}

function resolveRelative(base: string): string | undefined {
  for (
    const candidate of [
      base,
      `${base}.ts`,
      `${base}.tsx`,
      join(base, "index.ts"),
    ]
  ) {
    try {
      if (statSync(candidate).isFile()) return candidate;
    } catch { /* try next */ }
  }
  return undefined;
}

function extensionOf(path: string): ts.Extension {
  if (path.endsWith(".tsx")) return ts.Extension.Tsx;
  if (path.endsWith(".d.ts")) return ts.Extension.Dts;
  if (path.endsWith(".json")) return ts.Extension.Json;
  if (path.endsWith(".jsx")) return ts.Extension.Jsx;
  if (path.endsWith(".js")) return ts.Extension.Js;
  return ts.Extension.Ts;
}

//
// import map + libs
//

/**
 * Map a specifier to a real local file via the import map. Values in `importMap`
 * are already absolute (resolved against the deno.json that declared them), so
 * resolution does not depend on where hixide was launched.
 */
function mapSpecifier(
  spec: string,
  importMap: Readonly<Record<string, string>>,
): string | undefined {
  if (Object.hasOwn(importMap, spec)) return resolveRelative(importMap[spec]);
  // Prefix mapping: `@scope/pkg/` → directory. The mapped value is the absolute
  // directory; append the remainder after the prefix and resolve once.
  for (const key of Object.keys(importMap)) {
    if (key.endsWith("/") && spec.startsWith(key)) {
      return resolveRelative(join(importMap[key], spec.slice(key.length)));
    }
  }
  return undefined;
}

function isLocalSpecifier(value: string): boolean {
  return value.startsWith("./") || value.startsWith("../") ||
    value.startsWith("/") || isAbsolute(value);
}

/**
 * Walk upward from `cwd` to the enclosing Git root, or to the filesystem root
 * outside a Git repository. Merge local `imports` from any `deno.json` or
 * `deno.jsonc` files, and widen `root` across `deno.json`, `deno.jsonc`,
 * `tsconfig.json`, `package.json`, and `.git` markers.
 */
function discoverConfig(
  cwd: string,
): { importMap: Record<string, string>; root: string } {
  const importMap: Record<string, string> = {};
  let root = cwd;
  let dir = cwd;
  for (let depth = 0; depth < 64; depth++) {
    for (const file of ["deno.json", "deno.jsonc"]) {
      let raw: string;
      try {
        raw = readFileSync(join(dir, file), "utf8");
      } catch {
        continue;
      }
      root = dir;
      for (const [key, value] of Object.entries(parseImports(raw))) {
        if (Object.hasOwn(importMap, key)) continue;
        if (!isLocalSpecifier(value)) continue;
        importMap[key] = isAbsolute(value) ? value : join(dir, value);
      }
    }
    for (const marker of ["tsconfig.json", "package.json", ".git"]) {
      try {
        statSync(join(dir, marker));
        root = dir;
      } catch {
        // Marker absent at this level.
      }
    }
    try {
      statSync(join(dir, ".git"));
      break;
    } catch {
      // Continue up to the enclosing repository root.
    }
    const parent = dirname(dir);
    if (parent === dir) break;
    dir = parent;
  }
  return { importMap, root };
}

function parseImports(raw: string): Record<string, string> {
  // Deno configs are JSONC: they may carry comments and trailing commas.
  const { config, error } = ts.parseConfigFileTextToJson("deno.jsonc", raw);
  if (error !== undefined || !isObjectNotArray(config)) return {};
  const imports = config.imports;
  if (!isObjectNotArray(imports)) return {};
  const out: Record<string, string> = {};
  for (const [k, v] of Object.entries(imports)) {
    if (typeof v === "string") out[k] = v;
  }
  return out;
}

/** True if `child` is `parent` or sits beneath it (lexically). */
function lexicallyWithin(child: string, parent: string): boolean {
  const rel = relative(parent, child);
  return rel === "" || (!rel.startsWith("..") && !isAbsolute(rel));
}

/**
 * True if `child` sits beneath `parent` PHYSICALLY: the check canonicalizes
 * both sides, so an in-workspace symlink pointing outside the workspace does
 * not pass. `child` must exist (a nonexistent path cannot be read anyway).
 */
function within(child: string, parent: string): boolean {
  if (!lexicallyWithin(child, parent)) return false;
  try {
    return lexicallyWithin(
      realpathSync(child),
      realpathSync(parent),
    );
  } catch {
    return false;
  }
}

function readSourceFile(path: string): string {
  const selected = languageForFile(path);
  const selectedReadOnlyReason = readOnlyReasonFor(selected);
  if (selectedReadOnlyReason !== undefined) {
    throw new TypeError(selectedReadOnlyReason);
  }
  const decoded = decodeLanguageInput(path, readFileSync(path));
  const decodedReadOnlyReason = readOnlyReasonFor(decoded.language);
  if (decodedReadOnlyReason !== undefined) {
    throw new TypeError(decodedReadOnlyReason);
  }
  return decoded.source.text;
}

/** Directory holding the bundled `lib.*.d.ts`, derived from the ts module URL. */
function defaultLibDir(): string {
  return dirname(fileURLToPath(import.meta.resolve("typescript")));
}

//
// ast helpers
//

/** The deepest node whose range contains `pos`. */
function nodeAt(sf: ts.SourceFile, pos: number): ts.Node | undefined {
  let found: ts.Node | undefined;
  const visit = (n: ts.Node): void => {
    if (pos >= n.getStart(sf) && pos < n.getEnd()) {
      found = n;
      n.forEachChild(visit);
    }
  };
  sf.forEachChild(visit);
  return found;
}

/**
 * Suppress useless results so the card stays silent rather than say `any`. Also
 * tidies the type for a one-line card: drops the `import("/abs/path").` prefix
 * TypeScript emits for out-of-scope symbols, collapses whitespace, and clamps
 * the length.
 */
function usefulType(str: string): string | null {
  const tidy = str
    .replace(/import\("[^"]*"\)\./g, "")
    .replace(/\s+/g, " ")
    .trim();
  if (tidy === "" || tidy === "any" || tidy === "error") return null;
  return tidy.length > 72 ? `${tidy.slice(0, 71)}…` : tidy;
}

function safe<T>(fn: () => T): T | undefined {
  try {
    return fn();
  } catch {
    return undefined;
  }
}

/**
 * A TypeScript program, or a language service holding one, built lazily from
 * `make` and cached. A `make` that throws or yields nothing latches `failed`,
 * so a broken setup is not retried on every keystroke. `prewarm` builds
 * eagerly (and silently, since `build` already swallows its own failure).
 */
function lazyProgram<T>(
  make: () => T | undefined,
): { build: () => T | undefined; prewarm: () => void } {
  let program: T | undefined;
  let failed = false;
  const build = (): T | undefined => {
    if (program) return program;
    if (failed) return undefined;
    try {
      program = make();
      if (!program) failed = true;
      return program;
    } catch {
      failed = true;
      return undefined;
    }
  };
  return { build, prewarm: () => void build() };
}

/** Read the type string at `offset`: map `offset` to a (file, offset) with
 * `locate`, and ask the program there. Null when the program is unavailable,
 * the offset does not map, or any step throws. Shared by the blob and diff
 * factories' typeAt. */
function typeQuery(
  program: ProgramQueries,
  locate: (offset: number) => { path: string; offset: number } | null,
  offset: number,
): string | null {
  try {
    const at = locate(offset);
    return at ? program.typeAt(at.path, at.offset) : null;
  } catch {
    return null;
  }
}

/** The module a program worker runs. */
export const PROGRAM_WORKER = new URL(
  import.meta.url.endsWith(".mjs")
    ? "./programworker.mjs"
    : "./programworker.ts",
  import.meta.url,
);

/** What a program is built from: plain data, so that a worker can receive it. */
export interface ProgramSpec {
  readonly virtualFile?: VirtualFile;
  readonly importMap: Readonly<Record<string, string>>;
  readonly libDir: string | undefined;
  readonly cwd: string;

  /** The directory real-file reads stay within. */
  readonly root: string;

  /**
   * Real files the program can be rooted at. Its root is the one the latest
   * query named, or the first of them before any query. So a query about one
   * of them is answered from that file and what it imports, as Deno checks a
   * module, and the program parses only the files it has been rooted at and
   * what those import.
   */
  readonly realRoots: readonly string[];
}

/** How many moves of a program's root each file stays parsed for after the
 * program stops reaching it, so that going back to a file the viewer asked
 * about recently parses nothing again. */
const KEPT_ROOT_MOVES = 16;

/** The program `spec` describes, built on this thread when first queried, or
 * at once by `prewarm`, with its parsed files kept in `registry`. Every query
 * degrades to null or empty. */
export function localProgram(
  spec: ProgramSpec,
  registry: ts.DocumentRegistry = ts.createDocumentRegistry(),
): LocalProgram {
  const realRoots = new Set(spec.realRoots);
  let realRoot = spec.realRoots.at(0);
  // The service's releases of the files the program stopped reaching, by the
  // move of the root after which it made them, held back until
  // KEPT_ROOT_MOVES more moves.
  const heldReleases: (() => void)[][] = [[]];
  const { build, prewarm } = lazyProgram(() => {
    const host = makeHost(
      spec.virtualFile,
      spec.importMap,
      spec.libDir,
      spec.cwd,
      spec.root,
      () => realRoot,
    );
    const service = ts.createLanguageService(host, {
      ...registry,
      releaseDocumentWithKey: (
        path: ts.Path,
        key: ts.DocumentRegistryBucketKey,
        scriptKind: ts.ScriptKind,
        impliedNodeFormat?: ts.ResolutionMode,
      ) => {
        heldReleases[heldReleases.length - 1].push(() =>
          registry.releaseDocumentWithKey(
            path,
            key,
            scriptKind,
            impliedNodeFormat,
          )
        );
      },
    });
    service.getProgram();
    return service;
  });
  // The service, with its program rooted at `fileName` when that is one of
  // the real roots. The releases held back longest are made once the program
  // has taken back what it still reaches.
  const serviceFor = (fileName: string) => {
    if (realRoots.has(fileName) && fileName !== realRoot) {
      realRoot = fileName;
      heldReleases.push([]);
    }
    const service = build();
    service?.getProgram();
    if (heldReleases.length > KEPT_ROOT_MOVES) {
      for (const release of heldReleases.shift() ?? []) release();
    }
    return service;
  };
  return {
    prewarm,
    typeAt(fileName, offset) {
      try {
        const program = serviceFor(fileName)?.getProgram();
        return program ? typeStringAt(program, fileName, offset) : null;
      } catch {
        return null;
      }
    },
    definitionsAt(fileName, offset) {
      try {
        const service = serviceFor(fileName);
        const program = service?.getProgram();
        if (!service || !program) return [];
        // Copy each site to plain data, which a worker can send.
        return definitionsAtPosition(service, program, fileName, offset)
          .map(({ name, fileName, textSpan: { start, length } }) => ({
            name,
            fileName,
            textSpan: { start, length },
          }));
      } catch {
        return [];
      }
    },
  };
}

/**
 * The program behind a semantic service. A query that comes before `prewarm`
 * builds it on this thread. `prewarm` builds it in a worker instead, which
 * then answers every query, so that this thread stays free while it builds.
 * A query the worker does not answer, because it has failed or has not yet
 * started serving, ends the worker and builds the program on this thread, as
 * does every query once `dispose` has ended it.
 */
function programBackend(
  spec: ProgramSpec,
  startWorker: () => Worker = () => new Worker(PROGRAM_WORKER),
): ProgramQueries & { prewarm(): void; dispose(): void } {
  let local: ProgramQueries | undefined;
  let remote: WorkerProgram | undefined;
  let disposed = false;
  const fallback = (): ProgramQueries => {
    remote?.dispose();
    remote = undefined;
    return local ??= localProgram(spec);
  };
  return {
    prewarm() {
      if (!disposed && !local && !remote) {
        remote = workerProgram(spec, startWorker);
      }
    },
    dispose() {
      disposed = true;
      remote?.dispose();
      remote = undefined;
    },
    typeAt(fileName, offset) {
      const answer = remote?.ask({ question: "typeAt", fileName, offset });
      return answer ? answer.type : fallback().typeAt(fileName, offset);
    },
    definitionsAt(fileName, offset) {
      const answer = remote?.ask({
        question: "definitionsAt",
        fileName,
        offset,
      });
      return answer
        ? answer.definitions
        : fallback().definitionsAt(fileName, offset);
    },
  };
}

/** Internals exposed for tests only. */
export const _internal = {
  lazyProgram,
  makeHost,
  programBackend,
  signedNumericElementDefinitions,
};
