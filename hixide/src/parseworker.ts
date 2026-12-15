/**
 * A parse worker's entry: loaded in a Node worker thread by `workerParser`, it
 * gives each message the pager sends to a {@link parseWorkerReceiver}, which
 * sends the pager each answer once the pager has read the one before. The
 * protocol is in `backgroundparse.ts`; nothing outside a worker imports this
 * module.
 */

import { parentPort } from "node:worker_threads";
import {
  type ParseWorkerMessage,
  parseWorkerReceiver,
} from "./backgroundparse.ts";

if (parentPort !== null) {
  const port = parentPort;
  const receive = parseWorkerReceiver((answer) => port.postMessage(answer));
  port.on("message", (data: ParseWorkerMessage) => receive(data));
}
