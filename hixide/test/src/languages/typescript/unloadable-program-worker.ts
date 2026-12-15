/**
 * A program worker for the program worker tests that says it is serving and
 * then fails to load its program.
 */

import { parentPort } from "node:worker_threads";
import {
  type ProgramWorkerMessage,
  serveProgram,
} from "../../../../src/languages/typescript/programchannel.ts";
import type { ProgramSpec } from "../../../../src/languages/typescript/semantics.ts";

parentPort!.on("message", (data: ProgramWorkerMessage<ProgramSpec>) =>
  serveProgram(data, () => Promise.reject(new Error("no program")))
);
