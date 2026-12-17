import assert from "node:assert/strict";
import { Writable } from "node:stream";
import { pathToFileURL } from "node:url";
import { erlFlags, timeout } from "../config.mjs";

const elixir = "/data/elixir/bin/elixir";
const env = { PATH: "/data/otp/bin:/data/elixir/bin:/usr/bin:/bin", ERL_FLAGS: erlFlags };

const {
  KETTLECORN_BENCH_DISK: image,
  KETTLECORN_BENCH_DISTRO: distro,
  KETTLECORN_BENCH_SDK: sdk,
} = process.env;
assert(image && distro && sdk, "Run with nix develop .#bench-compare");
const { createKernel, openDisk, decodeSnapshot, encodeSnapshot } = await import(pathToFileURL(sdk).href);
export { decodeSnapshot, encodeSnapshot };

export async function startKernel({ readOnly = false, restore } = {}) {
  const disk = await openDisk(image, { snapshot: true, readOnly });
  return createKernel({ distro, disks: [disk], memoryMiB: 512, jit: true, restore });
}

export function spawnElixirTerminal(vm, program) {
  // Detachable sessions use a PTY. Disable echo so input stays out of the reply stream.
  return vm.spawn("/bin/sh", ["-c", 'stty -echo && exec "$@"', "bench", elixir, "-e", program], {
    env, timeout, detachable: true, detachTimeout: timeout,
  });
}

export async function withKernel(run) {
  const vm = await startKernel();
  const command = async (file, args, env) => {
    const result = await vm.exec(file, args, { env, timeout, signal: AbortSignal.timeout(timeout) });
    if (result.exitCode !== 0) throw new Error(JSON.stringify(result));
    return result.stdout.trim();
  };

  try {
    return await run({
      elixir: (args) => command(elixir, args, env),
      ready: async () => assert.equal(await command("/bin/true", []), ""),
      spawnElixir: (args) => vm.spawn(elixir, args, { env, pty: false, timeout }),
      spawnShell: () => vm.spawn("/bin/sh", ["-e"], { pty: false, timeout }),
    });
  } finally {
    await vm.stop();
  }
}

export async function withGuestPipes(child, run) {
  const stderr = child.stderr.pipeTo(Writable.toWeb(process.stderr), { preventClose: true });
  try {
    const [result, status] = await Promise.all([run(child), child.ended, stderr]);
    assert.deepEqual(status, { type: "exit", code: 0 });
    return result;
  } finally {
    await child.close();
  }
}
