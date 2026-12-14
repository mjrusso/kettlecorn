# Changelog

## Unreleased

### Upgrading

* Deploy the new Elixir package with its protocol 4 runtime. Use
  `mix kettlecorn.install` or deploy the runtime archive for the same release.
  Rebuild application bundles before starting them on the new runtime.
* `kettlecorn-launch` no longer accepts `--print-wasmtime-command`. Use the
  [direct launcher debugging procedure](guides/development.md#native-launcher).

### Security

* The Elixir package requires Mint `~> 1.12`. Run `mix deps.update mint hpax`
  in your host project and verify that `mix.lock` resolves HPAX to 1.1.1 or
  later. The runtime bundles Mint 1.12.0 and HPAX 1.1.1 with security fixes.
  If your application bundle supplies either library, update it there and
  rebuild the bundle. See the
  [Mint 1.12.0](https://github.com/elixir-mint/mint/blob/v1.12.0/CHANGELOG.md#v1120)
  and [HPAX 1.1.1](https://github.com/elixir-mint/hpax/blob/v1.1.1/CHANGELOG.md#v111)
  release notes.

### Checkpoints

* Use `Kettlecorn.save_checkpoint/3` to save a running VM started with
  `checkpointable: true`. Use `pause_and_save_checkpoint/3` and
  `resume_checkpoint/1` to hold and release the source.
* Use `Kettlecorn.save_boot_checkpoint/2`, `kettlecorn-run`, or
  `mix kettlecorn.run` to save
  [boot checkpoints](guides/checkpoints.md#boot-checkpoints).
* Restore with the `:checkpoint` option to `Kettlecorn.start_link/1`. The
  Elixir API and CLI can exchange archives that meet the
  [restore requirements](guides/checkpoints.md#restore-requirements).
  [Reserve a fresh generation](guides/checkpoints.md#restore-generations)
  before each restore attempt across all archives descended from the same
  original VM.
* Checkpointable and restored VMs default to a 128 MiB `:max_memory`, the
  same limit the CLI uses for checkpoints.
* Set `--restore-timeout` to limit the CLI restore command.
  See [Headless CLI](guides/checkpoints.md#headless-cli).
* The persistent checkpoint image cache can retain guest memory after the
  VM stops or the archive is deleted. Set `compile_cache: false` when
  starting or restoring a VM in Elixir to keep images out of the persistent
  cache. See [cache controls](guides/sandbox.md#component-cache).

### Checkpointable VM behavior

* In checkpointable and restored VMs, a delivered call keeps its pending
  slot until the guest replies. During capture and pauses, requests return
  `{:error, :checkpoint_in_progress}`, casts are dropped, and stdin is queued.
  See [capture behavior](guides/checkpoints.md#during-capture).
* Checkpointable and restored VMs apply an 8 MiB guest frame limit to
  messages, host calls, and proxy replies. This limit applies even if
  `:max_message_size` is larger.
* See [troubleshooting](guides/checkpoints.md#troubleshooting) for checkpoint
  save failures and what to check before retrying.
* If the host cannot decode a message from the guest because it is malformed,
  unrecognized, or over the `:max_message_size` decoding budget, later saves
  on that VM fail with `:checkpoint_unavailable`.
* In guest code, `Kettlecorn.Host.call/3` returns
  `{:error, :checkpoint_preparing}` from the time the guest receives a
  checkpoint request until the attempt finishes. See
  [host calls](guides/guest-api.md#host-calls).

## 0.4.0

### Upgrading

* Install a protocol 3 runtime with `mix kettlecorn.install` or replace the
  runtime in your deployment. Rebuild existing application bundles for the
  new runtime.
* Kettlecorn raises `ArgumentError` if you send a function in an eval binding
  or another guest request. If a host handler returns a function, Kettlecorn
  sends the guest `{:error, "invalid host function result"}`.

### New capabilities

* [Compile Mix projects](guides/running-applications.md#compiling-mix-projects)
  and their locked Hex dependencies in a guest with
  `Kettlecorn.Source.compile_project/2`. Use `Kettlecorn.Source.compile/2`
  to compile individual Elixir and Erlang source files.
* Set `:download` to `false` to compile offline. Use `:package_dir` for local
  tarballs, `:packages` for the tarball cache, and `:cache` for the build cache.
* [Reload application code](guides/running-applications.md#reloading-code)
  in a running VM with `Kettlecorn.reload/3`. Pass registered process names in
  `:code_change` to migrate their state. Reload requires a writable root.
* [Restrict guest writes](guides/sandbox.md#read-only-filesystem) with
  `filesystem: :read_only`. Use `filesystem: [writable_dirs: paths]` to grant
  writable scratch directories. On the CLI, use `--read-only` and repeat
  `--writable-dir PATH` for each scratch directory. `kettlecorn-run` exits with
  status 64 if you omit `PATH`.
* [Inspect application calls](guides/running-applications.md#call-reports)
  by compiling with `calls: true` or passing an existing bundle to
  `Kettlecorn.Source.calls/2`. Reports include imports, literal function
  references, and selected instructions.
* Resolve Hex dependencies with `Kettlecorn.Source.lock_project/2` and save
  the result as `mix.lock`. Enable `:reuse_package_builds` to use cached
  dependency builds when you change only files under `lib/` or `src/`.
* Combine application bundles for one VM with `Kettlecorn.Source.compose/2`.
* Count and limit reductions for a guest process and its descendants with
  [`Kettlecorn.Budget`](guides/guest-api.md#reduction-budgets).

### Runtime and tooling

* OTP 29.1.3 fixes term decoding bugs that could crash a guest VM.
* When no guest is executing, the launcher stops waking up every 10 ms to
  advance Wasmtime's epoch clock.

## 0.3.0

### Upgrading

* Protocol version 2 requires a matching runtime. Install it with
  `mix kettlecorn.install` or update your runtime bundle, then cook your
  applications again.
* Guest HTTP requests now honor the launcher's
  [proxy settings](guides/sandbox.md#proxies). Review them if you rely on
  direct connections. When a hostname is allowed by its resolved address,
  the launcher must connect directly.
* `mix kettlecorn.cook` now finds and validates the configured or cached
  runtime even without `--runtime`. An invalid or incompatible runtime
  blocks cooking. See [runtime selection](guides/running-applications.md#cooking-mix-applications).

### New capabilities

* Restrict sockets or HTTP to specific hostnames, IP addresses, ranges,
  and ports with `network: [allow: rules]` or `http: [allow: rules]`.
  The CLI accepts `--network-allow` and `--http-allow`. See
  [network allowlists](guides/sandbox.md#network-allowlists).
* Handle guest calls with named functions (`:handlers`) or a stateful
  `Kettlecorn.HostHandler` (`:handler`). The default limit is four pending
  calls per VM. When the guest cancels a call, Kettlecorn stops that call's
  function task or notifies the stateful handler if the reply was deferred.
  Owners who reply manually receive `{:kettlecorn, vm, {:host_call_cancel, reply_to}}`.
  See
  [host calls](guides/guest-api.md#host-calls).
* Set `max_reductions` in `Kettlecorn.eval/3` to limit work per evaluation.
  Replies report charged reductions even without a limit. If the evaluation
  exceeds its limit, the error map has `"kind" => "reductions"` and the VM
  can continue running.
* Load modules at boot with `preload: true`. The owner receives
  `{:kettlecorn, vm, {:late_load, module}}` for subsequent on-demand loads.
  Use `preload: :strict` to stop the VM on such a load. The CLI accepts
  `--preload on` or `--preload strict` and reports late loads on stderr.
* Read live linear memory, fuel use when metered, and launcher RSS on Linux
  with `Kettlecorn.stats/1`. Owners receive final stats in
  `{:kettlecorn, vm, {:stopped, stats}}`. If the launcher exits without
  reporting stats, the event carries `nil`.
* Convert decoded guest values for JSON encoding with
  `Kettlecorn.ETF.to_json/1`. It rejects unsupported values and map keys
  that convert to the same string.

### Runtime and tooling

* Install offline with `mix kettlecorn.install --archive PATH` or the
  `:archive` option to `Kettlecorn.Install.runtime/1`. Runtime downloads
  now honor [environment proxy settings](guides/running-applications.md#runtime-downloads).
* Launcher processes share cached compiled code, reducing memory per VM.
  Each component in the old cache is compiled again on first use.
* VM shutdown removes private directories faster and logs cleanup failures.

## 0.2.0

* Support embedding VMs in Rust applications through the `kettlecorn` crate.
* Share a versioned runtime cache with Rust. Discovery checks the release
  version, and concurrent first installs reuse the first published runtime.
* `mix kettlecorn.install` preserves invalid cache entries. Move them aside
  before retrying. At a destination you own, `--force` can replace a file or
  other non-directory entry.
* Check guest messages and host calls against advertised frame limits before
  sending. The conservative size check can reject messages that would fit,
  and rejects closures and native records. Rejected requests and oversized
  proxy replies return `{:error, :frame_too_large}`.
* Omit structured evaluation values that exceed client-supplied size or
  nesting limits, while preserving inspected text and captured stdout.

## 0.1.0 (2026-11-18)

Initial experimental release:

* Evaluate Elixir and Erlang in isolated WebAssembly VMs with configurable
  memory, execution, lifetime, and message limits.
* Call guest GenServers, exchange messages, and expose selected host operations.
* Cook Mix applications and run scripts or IEx with optional socket and HTTP access.
* Run guest code with `mix kettlecorn.run`.
* Report disabled HTTP access in Req before certificate or connection setup,
  with instructions for enabling the required grant.
* Install platform runtimes for Linux x86_64/ARM64 and Apple silicon macOS.

Component-model threading is experimental. See the sandbox guide before running
untrusted workloads.
