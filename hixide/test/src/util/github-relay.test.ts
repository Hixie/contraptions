import { createServer, type Server, type Socket } from "node:net";
import {
  assertEquals,
  assertRejects,
  describe,
  it,
} from "../../test-support.ts";
import {
  FrameReader,
  MAX_FRAME_BYTES,
  readDelivery,
  relayAddress,
} from "../../../src/util/github-relay.ts";

function buildFrame(rawHttpRequest: string): Uint8Array {
  const body = new TextEncoder().encode(rawHttpRequest);
  const frame = new Uint8Array(4 + body.byteLength);
  new DataView(frame.buffer).setUint32(0, body.byteLength);
  frame.set(body, 4);
  return frame;
}

function streamFromChunks(chunks: readonly Uint8Array[]): ReadableStream<Uint8Array> {
  return new ReadableStream<Uint8Array>({
    start(controller) {
      for (const chunk of chunks) controller.enqueue(chunk);
      controller.close();
    },
  });
}

async function listenLocal(
  onSocket: (socket: Socket) => void,
): Promise<{ server: Server; port: number }> {
  const server = createServer(onSocket);
  await new Promise<void>((resolve, reject) => {
    server.once("error", reject);
    server.listen(0, "127.0.0.1", () => resolve());
  });
  const addr = server.address();
  if (addr === null || typeof addr === "string") {
    server.close();
    throw new Error("expected TCP port");
  }
  return { server, port: addr.port };
}

describe("github-relay", () => {
  it("parses JSON and form-encoded frames, UUIDv1 delivery timestamps, and split byte chunks", async () => {
    // RFC 9562 Appendix A.1 UUIDv1 vector: 2022-02-22T19:22:22.000Z.
    const uuidV1 = "C232AB00-9414-11EC-B3C8-9F6BDECED846";
    const jsonReq = [
      "POST /webhook HTTP/1.1",
      "X-GitHub-Event: pull_request",
      `X-GitHub-Delivery: ${uuidV1}`,
      "Content-Type: application/json",
      "",
      JSON.stringify({ action: "opened", number: 42 }),
    ].join("\r\n");

    const formPayload = new URLSearchParams({
      payload: JSON.stringify({ action: "closed", merged: true }),
    }).toString();
    const formReq = [
      "POST /webhook HTTP/1.1",
      "x-github-event: pull_request",
      "x-github-delivery: 550e8400-e29b-41d4-a716-446655440000",
      "content-type: application/x-www-form-urlencoded; charset=utf-8",
      "",
      formPayload,
    ].join("\r\n");

    const f1 = buildFrame(jsonReq);
    const f2 = buildFrame(formReq);
    const combined = new Uint8Array(f1.byteLength + f2.byteLength);
    combined.set(f1, 0);
    combined.set(f2, f1.byteLength);

    // Feed 3 bytes at a time to exercise cross-chunk FrameReader assembly.
    const tinyChunks: Uint8Array[] = [];
    for (let i = 0; i < combined.byteLength; i += 3) {
      tinyChunks.push(combined.subarray(i, Math.min(i + 3, combined.byteLength)));
    }

    const reader = new FrameReader(streamFromChunks(tinyChunks));
    assertEquals(await readDelivery(reader), {
      delivery: {
        event: "pull_request",
        payload: { action: "opened", number: 42 },
        made: Date.parse("2022-02-22T19:22:22.000Z"),
      },
    });
    assertEquals(await readDelivery(reader), {
      delivery: {
        event: "pull_request",
        payload: { action: "closed", merged: true },
        made: undefined,
      },
    });
    assertEquals(await readDelivery(reader), undefined);
    reader.release();
  });

  it("reports malformed headers, missing events, bad payloads, truncated streams, and oversized frames", async () => {
    const noHeadEnd = buildFrame("POST / HTTP/1.1\r\nX-GitHub-Event: push");
    const noEvent = buildFrame("POST / HTTP/1.1\r\nContent-Type: application/json\r\n\r\n{}");
    const badForm = buildFrame(
      "POST / HTTP/1.1\r\nX-GitHub-Event: push\r\nContent-Type: application/x-www-form-urlencoded\r\n\r\nother=1",
    );
    const badJson = buildFrame(
      "POST / HTTP/1.1\r\nX-GitHub-Event: push\r\n\r\n{not-json",
    );
    const truncated = buildFrame("POST / HTTP/1.1\r\nX-GitHub-Event: push\r\n\r\n{}").subarray(0, 10);

    const reader = new FrameReader(
      streamFromChunks([noHeadEnd, noEvent, badForm, badJson, truncated]),
    );
    assertEquals(await readDelivery(reader), {
      unreadable: "a request had no end to its head",
    });
    assertEquals(await readDelivery(reader), {
      unreadable: "a request named no event",
    });
    const formRes = await readDelivery(reader);
    assertEquals(
      formRes?.unreadable?.includes("the form carries no payload"),
      true,
    );
    const jsonRes = await readDelivery(reader);
    assertEquals(
      jsonRes?.unreadable?.startsWith("a push delivery could not be read:"),
      true,
    );
    assertEquals(await readDelivery(reader), undefined);

    const oversizedPrefix = new Uint8Array(4);
    new DataView(oversizedPrefix.buffer).setUint32(0, MAX_FRAME_BYTES + 1);
    const badReader = new FrameReader(streamFromChunks([oversizedPrefix]));
    await assertRejects(
      () => readDelivery(badReader),
      "longer than the relay sends",
    );
  });

  it("connects over TCP via relayAddress, streams frames, and handles empty addresses, missing ports, and aborts", async () => {
    assertEquals(relayAddress(""), undefined);

    const missingPort = relayAddress("127.0.0.1");
    await assertRejects(() => missingPort!(), "names no port");
    await assertRejects(() => relayAddress("127.0.0.1:0")!(), "names no port");
    await assertRejects(
      () => relayAddress("127.0.0.1:80/extra")!(),
      "is not host:port",
    );
    await assertRejects(
      () => relayAddress("user@127.0.0.1:80")!(),
      "is not host:port",
    );
    await assertRejects(
      () => relayAddress("@127.0.0.1:80")!(),
      "is not host:port",
    );
    await assertRejects(
      () => relayAddress(" 127.0.0.1:80")!(),
      "is not host:port",
    );

    const { server, port } = await listenLocal((socket) => {
      socket.on("error", () => {});
      socket.write(
        buildFrame(
          'POST / HTTP/1.1\r\nX-GitHub-Event: ping\r\n\r\n{"zen":"keep it simple"}',
        ),
      );
      socket.end();
    });

    try {
      const connect = relayAddress(`127.0.0.1:${port}`)!;
      const preAborted = new AbortController();
      preAborted.abort(new Error("aborted before connect"));
      await assertRejects(
        () => connect(preAborted.signal),
        "aborted before connect",
      );

      const conn = await connect();
      const reader = new FrameReader(conn.readable);
      assertEquals(await readDelivery(reader), {
        delivery: {
          event: "ping",
          payload: { zen: "keep it simple" },
          made: undefined,
        },
      });
      assertEquals(await readDelivery(reader), undefined);
      reader.cancel();
      conn.close();

      // Cancelling an unread connection stream destroys the underlying socket.
      const conn2 = await connect();
      await conn2.readable.cancel();

      // Aborting while a TCP handshake is in flight rejects with the abort reason.
      const midAbort = new AbortController();
      const midPromise = connect(midAbort.signal);
      midAbort.abort(new Error("aborted in flight"));
      await assertRejects(() => midPromise, "aborted in flight");
    } finally {
      await new Promise<void>((resolve) => server.close(() => resolve()));
    }

    // Once the server is closed, connecting to its former port fails.
    const refused = relayAddress(`127.0.0.1:${port}`)!;
    await assertRejects(() => refused());
  });
});
