import assert from "node:assert/strict";
import { readFile, writeFile } from "node:fs/promises";
import { createInterface } from "node:readline";
import { readLines } from "../lines.mjs";
import { decodeSnapshot, encodeSnapshot, spawnElixirTerminal, startKernel } from "./guest.mjs";

const [mode, path] = process.argv.slice(2);
const input = createInterface({ input: process.stdin });
const requests = input[Symbol.asyncIterator]();

try {
  const { vm, terminal, output, replies } = await boot();
  try {
    for await (const request of requests) {
      if (request === "stop") break;
      if (request === "capture") {
        const snapshot = await vm.snapshot();
        await writeFile(path, encodeSnapshot(snapshot));
        console.log("saved");
        break;
      }
      await terminal.write(request + "\n");
      const reply = await replies.next();
      assert(!reply.done, "Elixir terminated before replying");
      console.log(reply.value);
    }
  } finally {
    output.close();
    await vm.stop();
  }
} finally {
  input.close();
  process.stdin.pause();
}

async function boot() {
  assert(mode === "fresh" || mode === "restore", `Unknown Unkernel fork mode: ${mode}`);
  const snapshot = mode === "restore" ? decodeSnapshot(await readFile(path)) : undefined;
  // This SDK release cannot save writes to an in-memory disk overlay.
  const vm = await startKernel({ readOnly: true, restore: snapshot });
  let output;
  try {
    let terminal;
    if (snapshot) {
      const sessionId = snapshot.ttys?.[0]?.id;
      assert(sessionId, "Snapshot is missing the Elixir terminal");
      terminal = await vm.attach(sessionId, { replay: false });
    } else {
      terminal = await spawnElixirTerminal(vm, await program());
    }
    output = readLines(terminal.output);
    const replies = output[Symbol.asyncIterator]();
    if (!snapshot) assert.equal((await replies.next()).value, "ready");
    return { vm, terminal, output, replies };
  } catch (error) {
    output?.close();
    await vm.stop();
    throw error;
  }
}

async function program() {
  const source = await readFile(new URL("../fork_state.exs", import.meta.url), "utf8");
  return source + `
Bench.ForkState.seed()
IO.puts("ready")
for request <- IO.stream(:stdio, :line) do
  IO.puts(JSON.encode!(Bench.ForkState.request(String.trim(request))))
end
`;
}
