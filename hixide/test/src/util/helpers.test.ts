import {
  assertEquals,
  describe,
  it,
} from "../../test-support.ts";
import { describeFailure } from "../../../src/util/describe-failure.ts";
import { maxOf, minOf } from "../../../src/util/math.ts";
import { spliceAll } from "../../../src/util/splice.ts";

describe("util helpers", () => {
  it("describes Error messages, functions with message properties, primitives, and hostile objects without throwing", () => {
    assertEquals(describeFailure(new Error("boom")), "boom");
    const fnWithMsg = Object.assign(() => {}, { message: "callable failure" });
    assertEquals(describeFailure(fnWithMsg), "callable failure");
    assertEquals(describeFailure({ message: 123 }), "[object Object]");
    assertEquals(describeFailure("plain string"), "plain string");
    assertEquals(describeFailure(404), "404");
    assertEquals(describeFailure(null), "null");

    const hostile = {
      get message(): string {
        throw new Error("getter exploded");
      },
    };
    assertEquals(describeFailure(hostile), "error could not be converted to text");
    assertEquals(
      describeFailure(Object.create(null)),
      "error could not be converted to text",
    );
  });

  it("computes minOf and maxOf over empty, finite, signed-zero, and NaN iterables", () => {
    assertEquals(minOf([]), Infinity);
    assertEquals(maxOf([]), -Infinity);
    assertEquals(minOf(new Set([7, -3, 12, 0])), -3);
    assertEquals(maxOf(new Set([7, -3, 12, 0])), 12);
    assertEquals(Object.is(minOf([0, -0]), -0), true);
    assertEquals(Object.is(maxOf([-0, 0]), 0), true);
    assertEquals(Number.isNaN(minOf([1, Number.NaN, 2])), true);
    assertEquals(Number.isNaN(maxOf([1, Number.NaN, 2])), true);
  });

  it("splices large iterables without spreading arguments and preserves sparse holes", () => {
    const large = Array.from({ length: 200_000 }, (_, i) => i);
    const target = [-1, 999, 1000, -2];
    const removed = spliceAll(target, 1, 2, large);
    assertEquals(removed, [999, 1000]);
    assertEquals(target.length, 200_002);
    assertEquals(target[0], -1);
    assertEquals(target[1], 0);
    assertEquals(target[200_000], 199_999);
    assertEquals(target[200_001], -2);

    // Sparse array holes after the splice point stay holes, matching Array.prototype.splice.
    const sparse = new Array<string>(4);
    sparse[0] = "a";
    sparse[1] = "drop";
    sparse[3] = "d";
    assertEquals(2 in sparse, false);
    const sparseRemoved = spliceAll(sparse, 1, 1, ["b1", "b2"]);
    assertEquals(sparseRemoved, ["drop"]);
    assertEquals(sparse.length, 5);
    assertEquals(sparse[0], "a");
    assertEquals(sparse[1], "b1");
    assertEquals(sparse[2], "b2");
    assertEquals(3 in sparse, false);
    assertEquals(sparse[4], "d");
  });
});
