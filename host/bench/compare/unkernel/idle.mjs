import assert from "node:assert/strict";
import { readLines } from "../lines.mjs";
import { withGuestPipes, withKernel } from "./guest.mjs";

const stopped = new Promise((resolve) => {
  process.stdin.once("end", resolve);
});
process.stdin.resume();

try {
  await withKernel((guest) => Promise.race([idle(guest), stopped]));
} finally {
  process.stdin.pause();
}

async function idle(guest) {
  const program = 'IO.puts(1 + 1); IO.read(:stdio, :line)';
  const child = await guest.spawnElixir(["-e", program]);
  await withGuestPipes(child, async ({ stdout }) => {
    const output = readLines(stdout);
    const lines = output[Symbol.asyncIterator]();
    try {
      assert.equal((await lines.next()).value, "2", "Expected the Elixir ready marker");
      console.log("ready");
      assert((await lines.next()).done, "Unexpected output from idle Elixir");
    } finally {
      output.close();
    }
  });
  throw new Error("Idle Elixir exited early");
}
