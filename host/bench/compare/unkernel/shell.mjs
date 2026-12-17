import { timeReply, withLines } from "../lines.mjs";
import { withGuestPipes, withKernel } from "./guest.mjs";

const builtin = "printf '2\\n'";
const external = "/usr/bin/" + builtin;
const warmups = 3;
const samples = 20;
const start = performance.now();

const stats = await withKernel(async (guest) => {
  const child = await guest.spawnShell();
  return withGuestPipes(child, (pipes) => withLines(pipes, async (lines) => {
    await timeReply(lines, builtin, "2");
    const ready = performance.now() - start;
    const builtinTimes = [];
    const externalTimes = [];
    for (let i = 0; i < warmups + samples; i++) {
      builtinTimes.push(await timeReply(lines, builtin, "2"));
      externalTimes.push(await timeReply(lines, external, "2"));
    }
    return { ready, builtin: builtinTimes.slice(warmups), external: externalTimes.slice(warmups) };
  }));
});
console.log(JSON.stringify(stats));
