import assert from "node:assert/strict";
import { createInterface } from "node:readline";
import { Readable } from "node:stream";
import { timeout } from "./config.mjs";

export function readLines(stdout) {
  return createInterface({ input: Readable.fromWeb(stdout), crlfDelay: Infinity });
}

export async function withLines({ stdin, stdout }, run) {
  const input = stdin.getWriter();
  const output = readLines(stdout);
  const lines = output[Symbol.asyncIterator]();
  let timer;
  const deadline = new Promise((_, reject) => {
    timer = setTimeout(() => reject(new Error("Timed out waiting for the benchmark process")), timeout);
  });

  async function exchange() {
    const result = await run({
      write: (line) => input.write(Buffer.from(line + "\n")),
      read: async () => {
        const line = await lines.next();
        assert(!line.done, "Benchmark process exited before its reply");
        return line.value;
      },
    });
    await input.close();
    assert((await lines.next()).done, "Unexpected output after the last reply");
    return result;
  }

  try {
    return await Promise.race([exchange(), deadline]);
  } finally {
    clearTimeout(timer);
    output.close();
  }
}

export async function timeReply(lines, request, expected) {
  const start = performance.now();
  await lines.write(request);
  const reply = await lines.read();
  const ms = performance.now() - start;
  assert.equal(reply, expected);
  return ms;
}
