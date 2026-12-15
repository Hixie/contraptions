/** Type predicates over the general shape of a value. */

/** A record whose string keys can be read but not assigned through this type. */
export type ReadonlyRecord = Readonly<Record<string, unknown>>;

/** True when `value` is a non-`null` object that is not an array. */
export function isObjectNotArray(value: unknown): value is ReadonlyRecord {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}
