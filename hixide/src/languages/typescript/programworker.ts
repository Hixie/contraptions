/**
 * A program worker's entry: loaded in a Node worker thread by the TypeScript
 * semantic service when it prewarms, it builds the program the first message
 * describes and answers the queries that arrive on that message's port. The
 * protocol is in `programchannel.ts`.
 */

import { parentPort } from "node:worker_threads";
import { type ProgramWorkerMessage, serveProgram } from "./programchannel.ts";
import type { ProgramSpec } from "./semantics.ts";

parentPort?.once("message", (data: ProgramWorkerMessage<ProgramSpec>) =>
  serveProgram(data, async (spec) => {
    const { localProgram } = await import("./semantics.ts");
    return localProgram(spec);
  })
);
