import { assertRejects, makeTempFile, remove, test, writeTextFile } from "./test-support.ts";
import { ViewError, viewMain } from "../src/mod.ts";

async function withTempFile(
  contents: string,
  fn: (path: string) => Promise<void>,
): Promise<void> {
  const path = await makeTempFile({ suffix: ".ts" });
  try {
    await writeTextFile(path, contents);
    await fn(path);
  } finally {
    await remove(path);
  }
}

test("viewMain: empty input throws a clean ViewError (no stack trace)", async () => {
  await withTempFile("", async (path) => {
    await assertRejects(
      () =>
        viewMain({
          color: "never",
          plain: true,
          lineNumbers: false,
          file: path,
        }),
      ViewError,
    );
  });
});

test("viewMain: whitespace-only input is treated as empty", async () => {
  await withTempFile("  \n\n\t\n", async (path) => {
    await assertRejects(
      () =>
        viewMain({
          color: "never",
          plain: true,
          lineNumbers: false,
          file: path,
        }),
      ViewError,
    );
  });
});
