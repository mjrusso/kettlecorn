import assert from "node:assert/strict";
import { execFile, spawn } from "node:child_process";
import { once } from "node:events";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { Readable, Writable } from "node:stream";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";
import { erlFlags, timeout } from "./config.mjs";
import { timeReply, withLines } from "./lines.mjs";
import { withGuestPipes, withKernel } from "./unkernel/guest.mjs";

const exec = promisify(execFile);
const trivial = ["-e", "IO.puts(1 + 1)"];
const loadWorkloads = "IO.read(:stdio, :line) |> String.trim() |> Base.decode64!() |> Code.eval_string()";
const requestWarmups = 20;
const requestSamples = 100;

async function timeElixir(run) {
  const start = performance.now();
  const output = await run(trivial);
  const ms = performance.now() - start;
  assert.equal(output, "2");
  return ms;
}

function median(sorted) {
  const middle = Math.floor(sorted.length / 2);
  return sorted.length % 2 ? sorted[middle] : (sorted[middle - 1] + sorted[middle]) / 2;
}

function summary(values) {
  const sorted = values.toSorted((a, b) => a - b);
  const bounds = `${sorted[0].toFixed(2)}–${sorted.at(-1).toFixed(2)}`;
  return `${median(sorted).toFixed(2)} [${bounds}]`;
}

function table(headers, rows) {
  const lines = [headers, ...rows];
  const widths = headers.map((_, i) => Math.max(...lines.map((cells) => cells[i].length)));
  for (const cells of lines) {
    console.log(cells.map((cell, i) => (i === 0 ? cell.padEnd(widths[i]) : cell.padStart(widths[i]))).join("  "));
  }
}

function checkRuns(runs, samples) {
  const { elixir, erts, workloads, files } = runs["Native Elixir"];

  for (const [name, run] of Object.entries(runs)) {
    assert.equal(run.elixir, elixir, name);
    assert.equal(run.erts, erts, name);
    assert.equal(run.schedulers, 1, name);
    assert.equal(run.files.length, samples + 1, name);
    for (const pass of run.files) assert.deepEqual(pass.result, files[0].result, name);
    for (const [task, times] of Object.entries(workloads)) {
      assert.equal(run.workloads[task].length, samples, task);
      for (const sample of run.workloads[task]) {
        assert.equal(sample.result, times[0].result, name + " " + task);
      }
    }
  }
}

async function measureWorkloads(name, pipes, payload) {
  console.error("Workloads, file I/O and warm requests in %s", name);
  return withLines(pipes, async (lines) => {
    await lines.write(payload);
    const run = JSON.parse(await lines.read());
    const times = [];
    for (let i = 0; i < requestWarmups + requestSamples; i++) {
      times.push(await timeReply(lines, String(i), String(i + 1)));
    }
    return { ...run, requests: times.slice(requestWarmups) };
  });
}

async function localWorkloads(name, file, args, env, payload) {
  const child = spawn(file, args, { env, stdio: ["pipe", "pipe", "inherit"], timeout });
  const closed = once(child, "close");
  try {
    const [run, [status, signal]] = await Promise.all([
      measureWorkloads(name, { stdin: Writable.toWeb(child.stdin), stdout: Readable.toWeb(child.stdout) }, payload),
      closed,
    ]);
    assert.equal(status, 0, `${file} exited with ${signal ?? status}`);
    return run;
  } finally {
    if (child.exitCode === null && child.signalCode === null) child.kill();
    await closed.catch(() => {});
  }
}

async function local(file, args, env) {
  const { stdout } = await exec(file, args, { env, timeout });
  return stdout.trim();
}

const runtime = process.env.KETTLECORN_RUNTIME;
const { kettlecorn: directVersion, platform: directPlatform } =
  JSON.parse(readFileSync(join(runtime, "manifest.json"), "utf8"));
const work = process.env.KETTLECORN_BENCH_WORK;
const nestedVersion = process.env.KETTLECORN_BENCH_NESTED_VERSION;
assert(nestedVersion, "Run with nix develop .#bench-compare");
const samples = Number(process.env.BENCH_COMPARE_SAMPLES ?? 7);
assert(Number.isSafeInteger(samples) && samples > 0, "BENCH_COMPARE_SAMPLES must be a positive integer");

const nativeEnv = { ...process.env, ERL_FLAGS: erlFlags };
const kettlecornCli = join(runtime, "bin/kettlecorn-run");
const native = (args) => local("elixir", args, nativeEnv);
const kettlecorn = (args) => local(kettlecornCli, args, process.env);
const runUnkernel = (script, ...args) => local(process.execPath, [
  fileURLToPath(new URL(`./unkernel/${script}`, import.meta.url)), ...args,
], process.env);

assert.equal(await native(trivial), "2");
// Warm the component cache before timing startup.
assert.equal(await kettlecorn(trivial), "2");

const startup = [
  { label: "Native Elixir", measure: () => timeElixir(native), times: [] },
  { label: "Kettlecorn CLI (warm cache)", measure: () => timeElixir(kettlecorn), times: [] },
  {
    label: "Unkernel (fresh guest and Elixir)",
    measure: () => timeElixir((args) => runUnkernel("startup.mjs", "elixir", ...args)),
    times: [],
  },
  {
    label: "Unkernel (SDK boot to /bin/true)",
    measure: async () => JSON.parse(await runUnkernel("startup.mjs", "boot")),
    times: [],
  },
];

const shells = [];
for (let i = 0; i < samples; i++) {
  for (const scenario of startup) scenario.times.push(await scenario.measure());
  shells.push(JSON.parse(await runUnkernel("shell.mjs")));
  console.error("Startup sample %d/%d", i + 1, samples);
}

const payload = readFileSync(join(work, "workloads.exs"), "base64");
const workloadArgs = (fixture) => ["-e", loadWorkloads, "--", String(samples), fixture];
const booted = { label: "Unkernel (Elixir in running guest)", times: [] };
const nestedName = `Kettlecorn ${nestedVersion} in Unkernel`;
const nested = { label: `${nestedName} (running guest, warm cache)`, times: [] };
const guestRuns = await withKernel(async (guest) => {
  await guest.ready();
  console.error("Compiling the Kettlecorn component inside Unkernel (untimed, can take several minutes)");
  assert.equal(await guest.kettlecorn(trivial), "2");

  for (let i = 0; i < samples; i++) {
    booted.times.push(await timeElixir(guest.elixir));
    nested.times.push(await timeElixir(guest.kettlecorn));
    console.error("Startup in running Unkernel guest %d/%d", i + 1, samples);
  }
  const unkernel = await withGuestPipes(await guest.spawnElixir(workloadArgs("/data/bench/files")), (pipes) =>
    measureWorkloads("Unkernel", pipes, payload));
  const nestedRun = await withGuestPipes(await guest.spawnKettlecorn(workloadArgs("/tmp/bench-files")), (pipes) =>
    measureWorkloads(nestedName, pipes, payload));
  return { Unkernel: unkernel, [nestedName]: nestedRun };
}, { memoryMiB: 1024 });

const runs = {
  "Native Elixir": await localWorkloads("Native Elixir", "elixir", workloadArgs(join(work, "files")), nativeEnv, payload),
  Kettlecorn: await localWorkloads("Kettlecorn", kettlecornCli, workloadArgs("/tmp/bench-files"), process.env, payload),
  ...guestRuns,
};
checkRuns(runs, samples);
const { elixir, erts, workloads, files } = runs["Native Elixir"];

console.log("\nHost architecture %s. Direct Kettlecorn %s (%s).", process.arch, directVersion, directPlatform);
console.log("Elixir %s, ERTS %s. BENCH_COMPARE_SAMPLES=%d. Median ms [min–max].", elixir, erts, samples);
console.log("\nStartup");
table(["Scenario", "Elapsed"],
  [...startup, booted, nested].map(({ label, times }) => [label, summary(times)]));

console.log("\nUnkernel shell (median ms [min–max], %d commands of each kind per boot)", shells[0].builtin.length);
table(["Scenario", "Elapsed"], [
  ["Boot to first shell reply", summary(shells.map(({ ready }) => ready))],
  ["Warm shell builtin printf", summary(shells.flatMap(({ builtin }) => builtin))],
  ["Warm shell external /usr/bin/printf", summary(shells.flatMap(({ external }) => external))],
]);

const runtimes = Object.keys(runs);
console.log("\nCompiled workloads");
table(["Workload", ...runtimes],
  Object.keys(workloads).map((task) => [
    task,
    ...Object.values(runs).map((run) => summary(run.workloads[task].map(({ us }) => us / 1000))),
  ]));

const filesystem = (path) => local("findmnt", ["-n", "-o", "FSTYPE,TARGET", "-T", path], process.env);
const [nativeFilesystem, kettlecornFilesystem] = await Promise.all([
  filesystem(work),
  filesystem(process.env.TMPDIR || "/tmp"),
]);
const { file_count: fileCount, bytes } = files[0].result;
const firstPasses = Object.values(runs).map(({ files }) => (files[0].us / 1000).toFixed(2));
const repeatPasses = Object.values(runs).map(({ files }) => summary(files.slice(1).map(({ us }) => us / 1000)));
console.log("\nSmall-file I/O (%d files, %d bytes, walk + stat + read)", fileCount, bytes);
console.log("Native Elixir: %s (host work directory)", nativeFilesystem);
console.log("Kettlecorn: %s (host private root, guest /tmp via WASI)", kettlecornFilesystem);
console.log("Unkernel: ext4 /data (snapshot disk)");
console.log("%s: Debian /tmp (private root accessed via WASI)", nestedName);
table(["Pass", ...runtimes], [
  ["First (ms)", ...firstPasses],
  ["Repeat (median ms [min–max])", ...repeatPasses],
]);

console.log("\nWarm Elixir stdin/stdout round trips (%d per runtime)", requestSamples);
table(["Runtime", "Median (ms)", "p95 (ms)"], Object.entries(runs).map(([name, { requests }]) => {
  const sorted = requests.toSorted((a, b) => a - b);
  const p95 = sorted[Math.ceil(sorted.length * 0.95) - 1];
  return [name, median(sorted).toFixed(3), p95.toFixed(3)];
}));
