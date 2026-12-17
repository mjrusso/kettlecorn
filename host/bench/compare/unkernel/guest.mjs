import assert from "node:assert/strict";
import { Writable } from "node:stream";
import { pathToFileURL } from "node:url";
import { erlFlags, timeout } from "../config.mjs";

const elixir = "/data/elixir/bin/elixir";
const env = { PATH: "/data/otp/bin:/data/elixir/bin:/usr/bin:/bin", ERL_FLAGS: erlFlags };
const kettlecorn = "/data/kettlecorn/bin/kettlecorn-run";
// Wasmtime's compiler workers would contend for the guest's emulated CPU.
const kettlecornEnv = { XDG_CACHE_HOME: "/tmp/kettlecorn-bench-cache", RAYON_NUM_THREADS: "1" };

const {
  KETTLECORN_BENCH_DISK: image,
  KETTLECORN_BENCH_DISTRO: distro,
  KETTLECORN_BENCH_SDK: sdk,
} = process.env;
assert(image && distro && sdk, "Run with nix develop .#bench-compare");
const { createKernel, openDisk, decodeSnapshot, encodeSnapshot } = await import(pathToFileURL(sdk).href);
export { decodeSnapshot, encodeSnapshot };

export async function startKernel({ readOnly = false, restore, memoryMiB = 512 } = {}) {
  const disk = await openDisk(image, { snapshot: true, readOnly });
  return createKernel({ distro, disks: [disk], memoryMiB, jit: true, restore });
}

export function spawnElixirTerminal(vm, program) {
  // Detachable sessions use a PTY. Disable echo so input stays out of the reply stream.
  return vm.spawn("/bin/sh", ["-c", 'stty -echo && exec "$@"', "bench", elixir, "-e", program], {
    env, timeout, detachable: true, detachTimeout: timeout,
  });
}

export async function withKernel(run, { memoryMiB } = {}) {
  const vm = await startKernel({ memoryMiB });
  const command = async (file, args, env) => {
    const result = await vm.exec(file, args, { env, timeout, signal: AbortSignal.timeout(timeout) });
    if (result.exitCode !== 0) throw new Error(JSON.stringify(result));
    return result.stdout.trim();
  };
  const spawn = (file, args, env) => vm.spawn(file, args, { env, pty: false, timeout });

  try {
    return await run({
      elixir: (args) => command(elixir, args, env),
      kettlecorn: (args) => command(kettlecorn, args, kettlecornEnv),
      ready: async () => assert.equal(await command("/bin/true", []), ""),
      spawnElixir: (args) => spawn(elixir, args, env),
      spawnKettlecorn: (args) => spawn(kettlecorn, args, kettlecornEnv),
      spawnShell: () => spawn("/bin/sh", ["-e"]),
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
