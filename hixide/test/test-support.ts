/** Shared test runner, assertion, and CLI subprocess helpers for hixide. */

import { AssertionError } from "node:assert/strict";
import { Buffer } from "node:buffer";
import { readFileSync, writeFileSync } from "node:fs";
import { mkdtemp, readFile, stat, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import process from "node:process";
import {
  after as afterAll,
  afterEach,
  before as beforeAll,
  beforeEach,
  describe as nodeDescribe,
  it as nodeIt,
  test as nodeTest,
} from "node:test";
import { inspect } from "node:util";
import {
  type CommandResult,
  makeTempDirSync,
  makeTempFile,
  makeTempFileSync,
  removePath as remove,
  removePathSync as removeSync,
  runCommand,
  runCommandSync,
} from "../src/util/process.ts";

export {
  afterAll,
  afterEach,
  beforeAll,
  beforeEach,
  makeTempDirSync,
  makeTempFile,
  makeTempFileSync,
  remove,
  removeSync,
  runCommand,
  runCommandSync,
};

export interface TestSpec<R = void | Promise<void>> {
  readonly name: string;
  readonly ignore?: boolean;
  fn(): R;
}

export type SuiteSpec = TestSpec<void>;

function registerCase<R>(
  runner: (
    name: string,
    options: { skip: boolean },
    fn: () => R,
  ) => unknown,
  nameOrSpec: string | TestSpec<R>,
  fn?: () => R,
): void {
  if (typeof nameOrSpec === "string") {
    void runner(nameOrSpec, { skip: false }, fn!);
    return;
  }
  void runner(
    nameOrSpec.name,
    { skip: nameOrSpec.ignore ?? false },
    () => nameOrSpec.fn(),
  );
}

/** Register a test suite by name and function or by spec object. */
export function describe(name: string, fn: () => void): void;
export function describe(spec: SuiteSpec): void;
export function describe(
  nameOrSpec: string | SuiteSpec,
  fn?: () => void,
): void {
  registerCase(nodeDescribe, nameOrSpec, fn);
}

describe.skip = (name: string, fn: () => void): void => {
  void nodeDescribe.skip(name, fn);
};

/** Register a BDD test case by name and function or by spec object. */
export function it(name: string, fn: () => void | Promise<void>): void;
export function it(spec: TestSpec): void;
export function it(
  nameOrSpec: string | TestSpec,
  fn?: () => void | Promise<void>,
): void {
  registerCase(nodeIt, nameOrSpec, fn);
}

it.skip = (name: string, fn: () => void | Promise<void>): void => {
  void nodeIt.skip(name, fn);
};

/** Register a test case by name and function or by spec object. */
export function test(name: string, fn: () => void | Promise<void>): void;
export function test(spec: TestSpec): void;
export function test(
  nameOrSpec: string | TestSpec,
  fn?: () => void | Promise<void>,
): void {
  registerCase(nodeTest, nameOrSpec, fn);
}

/** Create a temporary directory asynchronously. */
export function makeTempDir(
  options: { dir?: string; prefix?: string } = {},
): Promise<string> {
  return mkdtemp(join(options.dir ?? tmpdir(), options.prefix ?? "hixide-"));
}

/** Write UTF-8 text synchronously. */
export function writeTextFileSync(path: string | URL, data: string): void {
  writeFileSync(path, data, "utf8");
}

/** Read UTF-8 text synchronously. */
export function readTextFileSync(path: string | URL): string {
  return readFileSync(path, "utf8");
}

/** Write UTF-8 text asynchronously. */
export function writeTextFile(path: string | URL, data: string): Promise<void> {
  return writeFile(path, data, "utf8");
}

/** Read UTF-8 text asynchronously. */
export function readTextFile(path: string | URL): Promise<string> {
  return readFile(path, "utf8");
}

// ---------------------------------------------------------------------------
// Asymmetric matchers & deep equality
// ---------------------------------------------------------------------------

const ASYMMETRIC = Symbol("asymmetricMatcher");

interface AsymmetricMatcher {
  readonly [ASYMMETRIC]: (actual: unknown) => boolean;
  readonly description: string;
}

function isAsymmetric(value: unknown): value is AsymmetricMatcher {
  return typeof value === "object" && value !== null && ASYMMETRIC in value;
}

function isPlainRecord(value: unknown): value is Record<PropertyKey, unknown> {
  if (typeof value !== "object" || value === null) return false;
  const proto = Object.getPrototypeOf(value);
  return proto === Object.prototype || proto === null;
}

function ownEnumerableKeys(obj: object): PropertyKey[] {
  const syms = Object.getOwnPropertySymbols(obj).filter((s) =>
    Object.prototype.propertyIsEnumerable.call(obj, s)
  );
  return [...Object.keys(obj), ...syms];
}

function readProp(obj: object, key: PropertyKey): unknown {
  return (obj as Record<PropertyKey, unknown>)[key];
}

function isLeafSpecialObject(v: object): boolean {
  return v instanceof Date || v instanceof RegExp || v instanceof URL ||
    v instanceof Set || v instanceof Map || v instanceof Error ||
    v instanceof Uint8Array || ArrayBuffer.isView(v);
}

function deepEqual(
  a: unknown,
  b: unknown,
  seen = new Map<object, object>(),
): boolean {
  if (isAsymmetric(b)) return b[ASYMMETRIC](a);
  if (isAsymmetric(a)) return a[ASYMMETRIC](b);
  if (Object.is(a, b)) return true;
  if (
    typeof a !== "object" || a === null ||
    typeof b !== "object" || b === null
  ) {
    return false;
  }
  if (seen.get(a) === b) return true;
  const nextSeen = new Map(seen);
  nextSeen.set(a, b);

  if (a instanceof Date && b instanceof Date) {
    return Object.is(a.getTime(), b.getTime());
  }
  if (a instanceof RegExp && b instanceof RegExp) {
    return a.source === b.source && a.flags === b.flags;
  }
  if (a instanceof URL && b instanceof URL) {
    return a.href === b.href;
  }
  if (a instanceof Uint8Array && b instanceof Uint8Array) {
    return a.byteLength === b.byteLength && Buffer.compare(a, b) === 0;
  }
  if (ArrayBuffer.isView(a) && ArrayBuffer.isView(b)) {
    if (a.constructor !== b.constructor || a.byteLength !== b.byteLength) {
      return false;
    }
    return Buffer.compare(
      new Uint8Array(a.buffer, a.byteOffset, a.byteLength),
      new Uint8Array(b.buffer, b.byteOffset, b.byteLength),
    ) === 0;
  }
  if (Array.isArray(a) || Array.isArray(b)) {
    return Array.isArray(a) && Array.isArray(b) && a.length === b.length &&
      a.every((item, i) => deepEqual(item, b[i], nextSeen));
  }
  if (a instanceof Set || b instanceof Set) {
    if (!(a instanceof Set) || !(b instanceof Set) || a.size !== b.size) {
      return false;
    }
    const remaining = [...b];
    for (const item of a) {
      const idx = remaining.findIndex((cand) =>
        deepEqual(item, cand, nextSeen)
      );
      if (idx < 0) return false;
      remaining.splice(idx, 1);
    }
    return true;
  }
  if (a instanceof Map || b instanceof Map) {
    if (!(a instanceof Map) || !(b instanceof Map) || a.size !== b.size) {
      return false;
    }
    const remaining = [...b.entries()];
    for (const [ka, va] of a.entries()) {
      const idx = remaining.findIndex(([kb, vb]) =>
        deepEqual(ka, kb, nextSeen) && deepEqual(va, vb, nextSeen)
      );
      if (idx < 0) return false;
      remaining.splice(idx, 1);
    }
    return true;
  }
  if (a instanceof Error || b instanceof Error) {
    return a instanceof Error && b instanceof Error &&
      a.constructor === b.constructor &&
      a.name === b.name && a.message === b.message;
  }
  const plainA = isPlainRecord(a);
  const plainB = isPlainRecord(b);
  if (plainA !== plainB || (!plainA && a.constructor !== b.constructor)) {
    return false;
  }
  const entriesA = ownEnumerableKeys(a)
    .map((k) => [k, readProp(a, k)] as const)
    .filter(([, v]) => v !== undefined);
  const keysB = new Set(
    ownEnumerableKeys(b).filter((k) => readProp(b, k) !== undefined),
  );
  if (entriesA.length !== keysB.size) return false;
  for (const [key, valA] of entriesA) {
    if (!keysB.has(key) || !deepEqual(valA, readProp(b, key), nextSeen)) {
      return false;
    }
  }
  return true;
}

function matchesObject(
  actual: unknown,
  subset: unknown,
  seen = new Map<object, object>(),
): boolean {
  if (isAsymmetric(subset)) return subset[ASYMMETRIC](actual);
  if (Object.is(actual, subset)) return true;
  if (
    typeof actual !== "object" || actual === null ||
    typeof subset !== "object" || subset === null
  ) {
    return false;
  }
  if (seen.get(actual) === subset) return true;
  if (isLeafSpecialObject(subset) || isLeafSpecialObject(actual)) {
    return deepEqual(actual, subset, seen);
  }
  const nextSeen = new Map(seen);
  nextSeen.set(actual, subset);
  if (Array.isArray(subset)) {
    return Array.isArray(actual) && actual.length === subset.length &&
      subset.every((item, i) => matchesObject(actual[i], item, nextSeen));
  }
  for (const key of ownEnumerableKeys(subset)) {
    if (
      !(key in actual) ||
      !matchesObject(readProp(actual, key), readProp(subset, key), nextSeen)
    ) {
      return false;
    }
  }
  return true;
}

function format(v: unknown): string {
  return inspect(v, { depth: 6, maxArrayLength: 50 });
}

// ---------------------------------------------------------------------------
// @std/assert compatible assertions
// ---------------------------------------------------------------------------

export function assert(expr: unknown, msg?: string): asserts expr {
  if (!expr) {
    throw new AssertionError({
      message: msg ?? "Expected value to be truthy",
      actual: expr,
      expected: true,
    });
  }
}

export function assertEquals<T>(actual: T, expected: T, msg?: string): void {
  if (!deepEqual(actual, expected)) {
    throw new AssertionError({
      message: msg ??
        `Values are not equal:\nActual:   ${format(actual)}\nExpected: ${
          format(expected)
        }`,
      actual,
      expected,
    });
  }
}

export function assertNotEquals<T>(actual: T, expected: T, msg?: string): void {
  if (deepEqual(actual, expected)) {
    throw new AssertionError({
      message: msg ?? `Expected values not to be equal: ${format(actual)}`,
      actual,
    });
  }
}

export function assertStrictEquals<T>(
  actual: T,
  expected: T,
  msg?: string,
): void {
  if (!Object.is(actual, expected)) {
    throw new AssertionError({
      message: msg ??
        `Values are not strictly equal:\nActual:   ${
          format(actual)
        }\nExpected: ${format(expected)}`,
      actual,
      expected,
    });
  }
}

type ErrorConstructor<E extends Error = Error> = abstract new (
  ...args: never[]
) => E;

function verifyThrown(
  threw: boolean,
  thrown: unknown,
  defaultNoThrowMsg: string,
  errorClassOrMsg?: ErrorConstructor | string,
  msgIncludes?: string,
  msg?: string,
): Error {
  const customMsg = typeof errorClassOrMsg === "string" ? msgIncludes : msg;
  const expectedSubstr = typeof errorClassOrMsg === "string"
    ? errorClassOrMsg
    : msgIncludes;
  if (!threw) {
    throw new AssertionError({ message: customMsg ?? defaultNoThrowMsg });
  }
  if (!(thrown instanceof Error)) {
    throw new AssertionError({
      message: customMsg ?? `Thrown value is not an Error: ${format(thrown)}`,
      actual: thrown,
    });
  }
  const actualName = thrown.name;
  const actualMessage = thrown.message;
  if (
    typeof errorClassOrMsg === "function" &&
    !(thrown instanceof errorClassOrMsg)
  ) {
    throw new AssertionError({
      message: customMsg ??
        `Expected error to be instance of ${errorClassOrMsg.name}, got ${actualName}: ${actualMessage}`,
      actual: thrown,
    });
  }
  if (
    expectedSubstr !== undefined && !actualMessage.includes(expectedSubstr)
  ) {
    throw new AssertionError({
      message: customMsg ??
        `Expected error message ${JSON.stringify(actualMessage)} to include ${
          JSON.stringify(expectedSubstr)
        }`,
      actual: actualMessage,
      expected: expectedSubstr,
    });
  }
  return thrown;
}

export function assertThrows<E extends Error = Error>(
  fn: () => unknown,
  errorClass?: ErrorConstructor<E>,
  msgIncludes?: string,
  msg?: string,
): E;
export function assertThrows(
  fn: () => unknown,
  msgIncludes?: string,
  msg?: string,
): Error;
export function assertThrows(
  fn: () => unknown,
  errorClassOrMsg?: ErrorConstructor | string,
  msgIncludes?: string,
  msg?: string,
): Error {
  let threw = false;
  let thrown: unknown;
  try {
    fn();
  } catch (error) {
    threw = true;
    thrown = error;
  }
  return verifyThrown(
    threw,
    thrown,
    "Expected function to throw",
    errorClassOrMsg,
    msgIncludes,
    msg,
  );
}

export async function assertRejects<E extends Error = Error>(
  fn: () => PromiseLike<unknown>,
  errorClass?: ErrorConstructor<E>,
  msgIncludes?: string,
  msg?: string,
): Promise<E>;
export async function assertRejects(
  fn: () => PromiseLike<unknown>,
  msgIncludes?: string,
  msg?: string,
): Promise<Error>;
export async function assertRejects(
  fn: () => PromiseLike<unknown>,
  errorClassOrMsg?: ErrorConstructor | string,
  msgIncludes?: string,
  msg?: string,
): Promise<Error> {
  let threw = false;
  let thrown: unknown;
  try {
    await fn();
  } catch (error) {
    threw = true;
    thrown = error;
  }
  return verifyThrown(
    threw,
    thrown,
    "Expected promise to reject",
    errorClassOrMsg,
    msgIncludes,
    msg,
  );
}

// ---------------------------------------------------------------------------
// Jest / @std/expect compatible expect()
// ---------------------------------------------------------------------------

export interface ErrorCodeMatcher {
  readonly code: string;
}

export const PosixErrors = {
  NotFound: { code: "ENOENT" } satisfies ErrorCodeMatcher,
  PermissionDenied: { code: "EACCES" } satisfies ErrorCodeMatcher,
  NotADirectory: { code: "ENOTDIR" } satisfies ErrorCodeMatcher,
  IsADirectory: { code: "EISDIR" } satisfies ErrorCodeMatcher,
  AlreadyExists: { code: "EEXIST" } satisfies ErrorCodeMatcher,
} as const;

type ThrowExpected =
  | string
  | RegExp
  | Error
  | ErrorConstructor
  | ErrorCodeMatcher;

function isErrorCodeMatcher(v: unknown): v is ErrorCodeMatcher {
  return typeof v === "object" && v !== null &&
    !(v instanceof Error) && !(v instanceof RegExp) &&
    "code" in v && typeof v.code === "string";
}

function errorMatches(thrown: unknown, expected?: ThrowExpected): boolean {
  if (expected === undefined) return true;
  if (isErrorCodeMatcher(expected)) {
    return thrown instanceof Error && "code" in thrown &&
      thrown.code === expected.code;
  }
  const message = thrown instanceof Error ? thrown.message : String(thrown);
  if (typeof expected === "string") return message.includes(expected);
  if (expected instanceof RegExp) return expected.test(message);
  if (expected instanceof Error) return message.includes(expected.message);
  if (typeof expected === "function") return thrown instanceof expected;
  return false;
}

export interface Matchers<R = void> {
  toBe(expected: unknown): R;
  toEqual(expected: unknown): R;
  toContain(item: unknown): R;
  toContainEqual(item: unknown): R;
  toMatch(pattern: RegExp | string): R;
  toMatchObject(subset: Record<string, unknown> | readonly unknown[]): R;
  toThrow(expected?: ThrowExpected): R;
  toBeNull(): R;
  toBeUndefined(): R;
  toBeDefined(): R;
  toBeTruthy(): R;
  toBeGreaterThan(n: number | bigint): R;
  toBeGreaterThanOrEqual(n: number | bigint): R;
  toBeLessThan(n: number | bigint): R;
  toBeLessThanOrEqual(n: number | bigint): R;
  toHaveLength(n: number): R;
  toHaveProperty(keyPath: string | readonly string[], value?: unknown): R;
  toBeInstanceOf(ctor: abstract new (...args: never[]) => unknown): R;
  readonly not: Matchers<R>;
}

export interface ExpectChain extends Matchers<void> {
  readonly resolves: Matchers<Promise<void>>;
  readonly rejects: Matchers<Promise<void>>;
}

function withCustomMessage(
  customMessage: string | undefined,
  detail: string,
): string {
  return customMessage ? `${customMessage}: ${detail}` : detail;
}

function isIterable(v: unknown): v is Iterable<unknown> {
  return typeof v === "object" && v !== null && Symbol.iterator in v &&
    typeof v[Symbol.iterator] === "function";
}

function iterableValues(value: unknown): unknown[] | null {
  return isIterable(value) ? [...value] : null;
}

function evaluateSync(
  actual: unknown,
  negated: boolean,
  customMessage: string | undefined,
  check: () => { pass: boolean; msg: () => string },
): void {
  const { pass, msg } = check();
  if (negated ? pass : !pass) {
    throw new AssertionError({
      message: withCustomMessage(customMessage, msg()),
      actual,
    });
  }
}

function buildSyncMatchers(
  actual: unknown,
  negated: boolean,
  customMessage?: string,
): Matchers<void> {
  const check = (pass: boolean, label: string) =>
    evaluateSync(actual, negated, customMessage, () => ({
      pass,
      msg: () =>
        `Expected ${format(actual)} ${negated ? "not " : ""}${label}`,
    }));

  const matchers: Matchers<void> = {
    toBe(expected) {
      check(Object.is(actual, expected), `to be ${format(expected)}`);
    },
    toEqual(expected) {
      check(deepEqual(actual, expected), `to equal ${format(expected)}`);
    },
    toContain(item) {
      let pass = false;
      if (typeof actual === "string" && typeof item === "string") {
        pass = actual.includes(item);
      } else if (actual instanceof Set) {
        pass = actual.has(item);
      } else {
        const items = iterableValues(actual);
        if (items !== null) {
          pass = items.some((el) => Object.is(el, item));
        }
      }
      check(pass, `to contain ${format(item)}`);
    },
    toContainEqual(item) {
      const items = iterableValues(actual);
      const pass = items !== null && items.some((el) => deepEqual(el, item));
      check(pass, `to contain equal ${format(item)}`);
    },
    toMatch(pattern) {
      const str = String(actual);
      const pass = typeof pattern === "string"
        ? str.includes(pattern)
        : pattern.test(str);
      check(pass, `to match ${format(pattern)}`);
    },
    toMatchObject(subset) {
      check(
        matchesObject(actual, subset),
        `to match object ${format(subset)}`,
      );
    },
    toThrow(expected) {
      if (typeof actual !== "function") {
        throw new AssertionError({
          message: withCustomMessage(
            customMessage,
            `Expected a function in toThrow(), got ${format(actual)}`,
          ),
        });
      }
      let threw = false;
      let thrown: unknown;
      try {
        (actual as () => unknown)();
      } catch (error) {
        threw = true;
        thrown = error;
      }
      const pass = threw && errorMatches(thrown, expected);
      evaluateSync(thrown, negated, customMessage, () => ({
        pass,
        msg: () =>
          threw
            ? `Expected thrown ${format(thrown)} ${
              negated ? "not " : ""
            }to match ${format(expected)}`
            : "Expected function to throw, but it did not throw",
      }));
    },
    toBeNull() {
      check(actual === null, "to be null");
    },
    toBeUndefined() {
      check(actual === undefined, "to be undefined");
    },
    toBeDefined() {
      check(actual !== undefined, "to be defined");
    },
    toBeTruthy() {
      check(Boolean(actual), "to be truthy");
    },
    toBeGreaterThan(n) {
      check(
        (typeof actual === "number" || typeof actual === "bigint") &&
          actual > n,
        `to be > ${String(n)}`,
      );
    },
    toBeGreaterThanOrEqual(n) {
      check(
        (typeof actual === "number" || typeof actual === "bigint") &&
          actual >= n,
        `to be >= ${String(n)}`,
      );
    },
    toBeLessThan(n) {
      check(
        (typeof actual === "number" || typeof actual === "bigint") &&
          actual < n,
        `to be < ${String(n)}`,
      );
    },
    toBeLessThanOrEqual(n) {
      check(
        (typeof actual === "number" || typeof actual === "bigint") &&
          actual <= n,
        `to be <= ${String(n)}`,
      );
    },
    toHaveLength(n) {
      const len = typeof actual === "string" || Array.isArray(actual) ||
          actual instanceof Uint8Array
        ? actual.length
        : (typeof actual === "object" && actual !== null && "length" in actual
          ? readProp(actual, "length")
          : undefined);
      check(len === n, `to have length ${n} (got ${format(len)})`);
    },
    toHaveProperty(keyPath, value) {
      const segments = typeof keyPath === "string"
        ? keyPath.split(".")
        : [...keyPath];
      let cur: unknown = actual;
      let found = typeof cur === "object" && cur !== null;
      for (const seg of segments) {
        if (typeof cur !== "object" || cur === null || !(seg in cur)) {
          found = false;
          break;
        }
        cur = readProp(cur, seg);
      }
      const pass = found &&
        (arguments.length < 2 || deepEqual(cur, value));
      check(
        pass,
        `to have property ${format(keyPath)}${
          arguments.length >= 2 ? ` = ${format(value)}` : ""
        }`,
      );
    },
    toBeInstanceOf(ctor) {
      check(actual instanceof ctor, `to be instance of ${ctor.name}`);
    },
    get not(): Matchers<void> {
      return buildSyncMatchers(actual, !negated, customMessage);
    },
  };
  return matchers;
}

function buildAsyncMatchers(
  promiseValue: unknown,
  expectReject: boolean,
  negated: boolean,
  customMessage?: string,
): Matchers<Promise<void>> {
  const settle = async (): Promise<unknown> => {
    let rejected = false;
    let outcome: unknown;
    try {
      outcome = await promiseValue;
    } catch (error) {
      rejected = true;
      outcome = error;
    }
    if (expectReject && !rejected) {
      throw new AssertionError({
        message: withCustomMessage(
          customMessage,
          `Expected promise to reject, but it resolved with ${format(outcome)}`,
        ),
      });
    }
    if (!expectReject && rejected) {
      throw new AssertionError({
        message: withCustomMessage(
          customMessage,
          `Expected promise to resolve, but it rejected with ${
            format(outcome)
          }`,
        ),
      });
    }
    return outcome;
  };

  const wrap = <Args extends unknown[]>(
    run: (m: Matchers<void>, ...args: Args) => void,
  ) =>
  async (...args: Args): Promise<void> => {
    const value = await settle();
    run(buildSyncMatchers(value, negated, customMessage), ...args);
  };

  const matchers: Matchers<Promise<void>> = {
    toBe: wrap((m, e) => m.toBe(e)),
    toEqual: wrap((m, e) => m.toEqual(e)),
    toContain: wrap((m, e) => m.toContain(e)),
    toContainEqual: wrap((m, e) => m.toContainEqual(e)),
    toMatch: wrap((m, e) => m.toMatch(e)),
    toMatchObject: wrap((m, e) => m.toMatchObject(e)),
    async toThrow(expected) {
      const thrown = await settle();
      const pass = errorMatches(thrown, expected);
      if (negated ? pass : !pass) {
        throw new AssertionError({
          message: withCustomMessage(
            customMessage,
            `Expected rejected ${format(thrown)} ${
              negated ? "not " : ""
            }to match ${format(expected)}`,
          ),
          actual: thrown,
        });
      }
    },
    toBeNull: wrap((m) => m.toBeNull()),
    toBeUndefined: wrap((m) => m.toBeUndefined()),
    toBeDefined: wrap((m) => m.toBeDefined()),
    toBeTruthy: wrap((m) => m.toBeTruthy()),
    toBeGreaterThan: wrap((m, n) => m.toBeGreaterThan(n)),
    toBeGreaterThanOrEqual: wrap((m, n) => m.toBeGreaterThanOrEqual(n)),
    toBeLessThan: wrap((m, n) => m.toBeLessThan(n)),
    toBeLessThanOrEqual: wrap((m, n) => m.toBeLessThanOrEqual(n)),
    toHaveLength: wrap((m, n) => m.toHaveLength(n)),
    toHaveProperty: (keyPath, ...rest) =>
      settle().then((value) => {
        const m = buildSyncMatchers(value, negated, customMessage);
        if (rest.length > 0) m.toHaveProperty(keyPath, rest[0]);
        else m.toHaveProperty(keyPath);
      }),
    toBeInstanceOf: wrap((m, c) => m.toBeInstanceOf(c)),
    get not(): Matchers<Promise<void>> {
      return buildAsyncMatchers(
        promiseValue,
        expectReject,
        !negated,
        customMessage,
      );
    },
  };
  return matchers;
}

export function expect(actual: unknown, customMessage?: string): ExpectChain {
  const sync = buildSyncMatchers(actual, false, customMessage);
  return {
    ...sync,
    get resolves() {
      return buildAsyncMatchers(actual, false, false, customMessage);
    },
    get rejects() {
      return buildAsyncMatchers(actual, true, false, customMessage);
    },
  };
}

expect.stringMatching = (pattern: RegExp | string): unknown => ({
  [ASYMMETRIC]: (actual: unknown) =>
    typeof actual === "string" &&
    (typeof pattern === "string"
      ? actual.includes(pattern)
      : pattern.test(actual)),
  description: `StringMatching(${String(pattern)})`,
});

// ---------------------------------------------------------------------------
// CLI subprocess helpers
// ---------------------------------------------------------------------------

const ROOT = join(import.meta.dirname, "..");
const CLI_ENTRY = join(ROOT, "cli.ts");

/** Tagged template helper splitting a command string on whitespace. */
export function argv(
  strings: TemplateStringsArray,
  ...values: (string | readonly string[])[]
): string[] {
  const out: string[] = [];
  for (let i = 0; i < strings.length; i++) {
    const parts = strings[i].trim().split(/\s+/).filter(Boolean);
    out.push(...parts);
    if (i < values.length) {
      const value = values[i];
      if (typeof value === "string") out.push(value);
      else out.push(...value);
    }
  }
  return out;
}

/** Run `cli.ts` in a subprocess and return raw stdout/stderr bytes. */
export function runHixideBytes(
  args: readonly string[],
  options?: { stdin?: string | Uint8Array; cwd?: string },
): Promise<CommandResult> {
  const input = options?.stdin === undefined
    ? undefined
    : typeof options.stdin === "string"
    ? new TextEncoder().encode(options.stdin)
    : options.stdin;
  return runCommand(process.execPath, {
    args: [CLI_ENTRY, ...args],
    cwd: options?.cwd ?? ROOT,
    input,
    stdout: "piped",
    stderr: "piped",
  });
}

/** Run `cli.ts` in a subprocess and return exit code plus split output lines. */
export async function runHixide(
  args: readonly string[],
  options?: { stdin?: string | Uint8Array; cwd?: string },
): Promise<{ code: number; stdout: string[]; stderr: string[] }> {
  const output = await runHixideBytes(args, options);
  const decoder = new TextDecoder();
  const split = (bytes: Uint8Array) => {
    const text = decoder.decode(bytes);
    return text === "" ? [] : text.replace(/\n$/, "").split("\n");
  };
  return {
    code: output.code,
    stdout: split(output.stdout),
    stderr: split(output.stderr),
  };
}

/** True when `path` exists on disk. */
export async function exists(path: string): Promise<boolean> {
  try {
    await stat(path);
    return true;
  } catch {
    return false;
  }
}

/** Quote a single argument for POSIX `/bin/sh`. */
export function shellQuote(arg: string): string {
  return `'${arg.replaceAll("'", "'\\''")}'`;
}
