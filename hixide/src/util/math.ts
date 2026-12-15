/**
 * Minimum and maximum over a collection of numbers without spreading into
 * `Math.min` or `Math.max` arguments.
 */

/** The smallest of `values`, or `Infinity` when there are none. */
export function minOf(values: Iterable<number>): number {
  let result = Infinity;
  for (const value of values) result = Math.min(result, value);
  return result;
}

/** The largest of `values`, or `-Infinity` when there are none. */
export function maxOf(values: Iterable<number>): number {
  let result = -Infinity;
  for (const value of values) result = Math.max(result, value);
  return result;
}
