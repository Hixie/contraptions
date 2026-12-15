import { statSync } from "node:fs";
import { assert, describe, expect, it, runHixideBytes } from "./test-support.ts";


import { realFileGateway } from "../src/filegateway.ts";
import { loadViewInput } from "../src/loadinput.ts";

const PROCFS_PATH = "/proc/self/cmdline";

describe("view-procfs", () => {
  const linuxIt = process.platform === "linux" ? it : it.skip;

  linuxIt("reads zero-sized virtual files through EOF", async () => {
    expect(statSync(PROCFS_PATH).size).toBe(0);
    const input = await loadViewInput(
      PROCFS_PATH,
      PROCFS_PATH,
      undefined,
      true,
      false,
    );

    assert(input.kind === "bytes");
    assert(input.bytes.length > 0);
    expect(input.language?.id).toBe("binary");
    expect(input.extent).toEqual({
      byteLength: input.bytes.length,
      complete: true,
    });
  });

  linuxIt("opens a zero-sized procfs file through the real gateway", () => {
    expect(statSync(PROCFS_PATH).size).toBe(0);
    const opened = realFileGateway().open(PROCFS_PATH);
    assert(opened !== null);
    assert(opened.text.length > 0);
    expect(opened.source.editable).toBe(false);
    const rendered = opened.source.render?.(
      opened.source.parse(opened.text),
    );
    assert(rendered !== undefined);
    assert(rendered.lines[0].text.startsWith("00000000  "));
    expect(rendered.lines.at(-1)?.text.includes("preview stopped")).toBe(
      false,
    );
  });

  linuxIt("renders a zero-sized procfs file through `hixide`", async () => {
    expect(statSync(PROCFS_PATH).size).toBe(0);
    const result = await runHixideBytes([
      "--plain",
      "--color",
      "never",
      PROCFS_PATH,
    ]);

    const decoder = new TextDecoder();
    expect(result.code, decoder.decode(result.stderr)).toBe(0);
    const stdout = decoder.decode(result.stdout).split("\n").filter(Boolean);
    assert(stdout[0].startsWith("00000000  "), stdout.join("\n"));
    expect(stdout.at(-1) === "00000000").toBe(false);
  });
});
