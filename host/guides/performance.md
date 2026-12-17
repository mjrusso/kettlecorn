# Performance

Starting a VM copies the guest filesystem and boots OTP. The launcher
compiles the emulator on a cache miss. Reuse a VM for repeated evaluations
from the same tenant. Give mutually untrusted tenants separate VMs. See
[component cache](sandbox.md#component-cache) for cache configuration and
trust requirements.

[Checkpoint restores](checkpoints.md#restoring) stage a private root.
Importing an archive reads the whole file to verify its digest and holds
the saved guest memory, up to 128 MiB, in memory while the launcher
compiles a checkpoint image from it. Compiled images are cached (see
[component cache](sandbox.md#component-cache)). Measure the first restore,
which compiles the image, separately from restores that reuse it. On Linux,
restores from the same cached image can share unchanged pages.

## Local benchmarks

From the repository root, inside `nix develop`:

```sh
just bench-startup
just bench-checkpoints
just bench-workloads
just bench-memory
just bench-rust
```

`just bench` runs all five suites. `BENCH_TIME` sets seconds per scenario for
the startup, checkpoint, and workload benchmarks (defaults: 10, 10, and 5
seconds).

```sh
BENCH_TIME=30 just bench
```

The suites print results to the terminal. Keep benchmark results outside the
source tree.

### Startup

`host/bench/startup.exs` measures VM start and stop with a warm cache, with
compilation caching disabled, and with `preload: true`. It also measures
`Kettlecorn.run/2`, concurrent VM starts, and the script CLI. Native
`elixir -e` serves as the baseline.
Startup includes root copying and guest boot.

The checkpoint comparison times `Kettlecorn.start/1` until the VM is ready.
It measures a fresh checkpointable boot, a restore with an empty image
cache, and a restore with an image compiled by an earlier restore. Both
restore scenarios use the same archive. Each cache-miss sample gets a fresh
cache directory and compiles the checkpoint image directly from the
runtime's component source. Archive creation, checking restored state, and
stopping the VM run outside the timer.

### Checkpoint capture

`host/bench/checkpoints.exs` times `Kettlecorn.save_checkpoint/3` and
`Kettlecorn.pause_and_save_checkpoint/3` on a running VM. Both timings include
writing the archive. It measures `Kettlecorn.resume_checkpoint/1` separately,
starting with the source already paused.

The CLI scenarios time `kettlecorn-run` through process exit. Save starts
the application and writes the archive. Restore reuses a compiled image
and includes the shell that pipes a line to the CLI. The guest checks the
saved state and exits. The suite prints archive sizes and reports the median,
p95, and sample count. Increase `BENCH_TIME` to collect more samples for
slow scenarios. With few samples, p95 is close to the slowest observation.

### Workloads

`host/bench/workloads.exs` measures message round trips, GenServer calls,
evaluation, and programs compiled on both sides. Compiled guest programs use
the BEAM interpreter in WebAssembly; native programs use the host JIT.
Source evaluation uses `erl_eval` on both sides. Guest timings include the
host/guest round trip.

The sort uses the same random seed on every run. The process workload sums
the messages and returns one integer.

### Memory

On Linux, `just bench-memory` starts idle Kettlecorn VMs and reads
`/proc/<pid>/smaps_rollup` for each launcher. It reports mean resident
set size (RSS), private memory, and proportional set size (PSS) per VM,
plus total PSS. PSS divides shared pages among the processes that map
them. Set `BENCH_VMS` to change the number of VMs (default 8).

### Runtime comparison

On Linux, the opt-in `bench-compare` suite compares Kettlecorn and
[Unkernel](https://github.com/pithings/unkernel), with native Elixir as a
timing baseline. It measures startup, shell latency, workloads, file I/O,
request latency, idle memory, and checkpoint forks.

Complete the [development setup](development.md#setup), then run this
command from the repository root. The suite requires
`/proc/self/smaps_rollup`.

```sh
nix develop .#bench-compare -c just bench-compare
```

This shorter run uses `BENCH_COMPARE_SAMPLES=1` and two VMs per batch.

```sh
BENCH_COMPARE_SAMPLES=1 BENCH_VMS=2 nix develop .#bench-compare -c just bench-compare
```

Startup timings run through command exit. The Kettlecorn CLI uses a warm
component cache. Unkernel's fresh-start timing includes launching Node,
booting Debian, running Elixir, and shutting down the guest. A second
case starts Elixir in an already-running guest. The `/bin/true` control
measures from opening the guest disk through the first command exit.
The shell benchmark measures boot through the first reply from a Debian
`/bin/sh` session on SDK pipes. In that same shell it alternates builtin
`printf` and external `/usr/bin/printf`, with three warmups and 20 timed
round trips per command per boot.

The in-guest startup, workload, file I/O, and request measurements run stock
Elixir and the released ARM64 Kettlecorn CLI in the same 1 GiB Debian guest.
Unkernel uses 512 MiB guests for fresh starts, shell probes, idle memory,
and forks. Nested Kettlecorn startup uses a warm component cache.
Compiling the component before those samples can take several minutes.

For the workload comparison, all four configurations load the same compiled
BEAM files. Each workload is timed inside BEAM after three warmups.
The table shows the median and range for each runtime. Each run uses one
normal BEAM scheduler, and the sort uses the same seed on each runtime.
Set `BENCH_COMPARE_SAMPLES` to change the number of startup samples,
workload samples, and repeat file passes (default 7).

The small-file benchmark walks 16 directories, calling `stat` on each of
the 2,048 files and reading all 512 bytes from each. Each runtime writes
the same fixture before timing begins. The report shows the first pass
separately from repeat passes. Files may already be in cache from fixture
creation. Native Elixir uses the host work directory, Kettlecorn uses guest
`/tmp` in its private root via WASI, and Unkernel uses the ext4 snapshot
mounted at `/data`.
Kettlecorn inside Unkernel stages its private root in Debian's `/tmp`.

The warm request benchmark keeps each Elixir process running after its
workloads. The host sends one line at a time and waits for a reply with
the incremented number before sending the next request. The report shows
median and p95 host-side latency over 100 requests after 20 warmups. The
round trip includes local pipes for native Elixir, the Kettlecorn CLI's
stdio for Kettlecorn, SDK pipes for stock Elixir under Unkernel, and both
the CLI's stdio and SDK pipes for nested Kettlecorn.

The fork comparison initializes 4 MiB of Elixir state in memory. Kettlecorn
saves a live checkpoint and Unkernel saves a machine snapshot. Unkernel keeps
the OTP disk read-only and reattaches to the saved Elixir terminal after
restore. The report lists capture time to file and archive size separately.

Each runtime starts one VM and a batch of `BENCH_VMS` VMs sequentially,
with a fresh initialization as the baseline. The restore cases time the
first restore, a repeat restore, and a batch of repeat restores. The first
Kettlecorn restore compiles the checkpoint image. Unkernel decodes the
snapshot file for each restore. The report gives time to the first and
last verified replies and total host PSS before and after all guests
replace their saved data. Each case runs once.

The comparison shell uses nixpkgs' native OTP. Setup checks that host OTP
and Elixir match Kettlecorn's runtime manifest, and the timing driver
verifies the ERTS version across all four configurations. The shell fetches
the pinned Unkernel SDK and Debian image, and caches an ext4 disk built from
the stock ARM64 OTP and Elixir archives and a Kettlecorn ARM64 release.
Nix verifies that the release has the same OTP and Elixir versions. The
tables identify the nested ARM64 release by version. The report also
prints the host architecture and the direct Kettlecorn runtime's version
and platform. The direct case uses the checkout's runtime by default.
Set `KETTLECORN_RUNTIME` to use a different runtime with matching OTP and
Elixir versions. When OTP or Elixir changes, update the affected archive
pins in `flake.nix`.

The idle-memory comparison runs before the checkpoint fork measurements
and uses `BENCH_VMS` guests per runtime. It reads `smaps_rollup` from one
launcher per Kettlecorn guest and one Node process per Unkernel guest.
The Node measurement includes Debian, ARM64 translation, and the guest
BEAM. The report gives total PSS and mean RSS, private memory, and PSS per
guest. The Elixir process that collects the samples is outside both totals.

### Rust embedding

```sh
just bench-rust
BENCH_SAMPLES=100 just bench-rust
BENCH_CHECKPOINT_SAMPLES=3 just bench-rust checkpoints
```

The Rust suite runs an optimized build. It compares startup with an empty
disk cache, startup in a second process using that cache, and startup of
another VM on the same `Runtime`. It times `Runtime::warm_up` separately
from `Runtime::start`.

For dispatch, `Vm::call` and `Vm::eval` alternate on one running VM and
send the same GenServer request. The suite reports minimum, median, and
95th-percentile latency for each of three rounds. `BENCH_SAMPLES` sets the sample
count per operation per round and defaults to 2,000.
The callback benchmark reports the mean time per call over 10,000 calls in
one `Vm::eval`. The timing includes the guest loop and evaluation overhead.

The checkpoint benchmark reports `Vm::capture_checkpoint`,
`CapturedCheckpoint::prepare`, and `PreparedCheckpoint::start` timings
alongside the total for those three operations. Each pipeline sample begins
with an empty checkpoint image cache. The suite also times archive export,
archive import with a cached image, and repeated starts from the same
prepared checkpoint. It prints the archive size. `BENCH_CHECKPOINT_SAMPLES`
sets the count per operation and defaults to 10. The Rust suite uses a
nearest-rank p95, which equals the slowest sample for counts below 20.

After `Runtime::warm_up`, the usage benchmark starts `BENCH_VMS` metered VMs.
It reports boot fuel and linear memory for the first VM and, on Linux, the
increase in process RSS, private memory, and PSS per idle VM. It then measures
fuel used while one VM waits on a host call for `BENCH_IDLE_SECONDS` (default 30).
