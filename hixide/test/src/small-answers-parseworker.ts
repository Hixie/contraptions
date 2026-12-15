/**
 * A parse worker that sends any result holding more than four spans and
 * structure nodes in parts, so that a test can show the pager puts a result
 * sent in parts back together as the worker had it.
 */

import { parentPort } from "node:worker_threads";
import {
  type ParseWorkerMessage,
  parseWorkerReceiver,
} from "../../src/backgroundparse.ts";

const port = parentPort!;
const receive = parseWorkerReceiver(
  (answer) => port.postMessage(answer),
  undefined,
  4,
);

port.on("message", (data: ParseWorkerMessage) => receive(data));
