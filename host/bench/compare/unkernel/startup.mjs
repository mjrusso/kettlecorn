import { withKernel } from "./guest.mjs";

const [probe, ...args] = process.argv.slice(2);

switch (probe) {
  case "elixir":
    console.log(await withKernel((guest) => guest.elixir(args)));
    break;
  case "boot": {
    const start = performance.now();
    console.log(await withKernel(async (guest) => {
      await guest.ready();
      return performance.now() - start;
    }));
    break;
  }
  default:
    throw new Error(`Unknown Unkernel startup probe: ${probe}`);
}
