# Changelog

## Unreleased

### Upgrading

* Deploy applications built with the new crate alongside its protocol 4
  runtime. Use `Runtime::install()` with the `installer` feature or deploy the
  runtime archive for the same release. Rebuild application bundles before
  starting them on the new runtime.
* `kettlecorn-launch` no longer accepts `--print-wasmtime-command`. Use the
  [direct launcher debugging procedure](https://github.com/mjrusso/kettlecorn/blob/main/host/guides/development.md#native-launcher).

### Security

* The guest runtime bundles Mint 1.12.0 and HPAX 1.1.1 with security fixes.
  If your application bundle supplies either library, update it in the
  application and rebuild the bundle. See the
  [Mint 1.12.0](https://github.com/elixir-mint/mint/blob/v1.12.0/CHANGELOG.md#v1120)
  and [HPAX 1.1.1](https://github.com/elixir-mint/hpax/blob/v1.1.1/CHANGELOG.md#v111)
  release notes.

### Checkpoints

* Start a VM with `Runtime::start_checkpointable`. Use `Vm::checkpoint`
  to prepare a local restore or `Vm::pause_checkpoint` to capture and hold
  the source VM. See
  [live checkpoints](https://github.com/mjrusso/kettlecorn/blob/main/rust/README.md#live-checkpoints).
* Use `Vm::capture_checkpoint` and `CapturedCheckpoint::export` to write
  an archive. Use `Runtime::import_checkpoint` to prepare it for restore. See
  [portable checkpoints](https://github.com/mjrusso/kettlecorn/blob/main/rust/README.md#portable-checkpoints).
* Use `PreparedCheckpoint::start` to restore a prepared image. Reserve a fresh
  generation before every restore attempt across all checkpoints descended from
  the same original VM. See the
  [generation rules](https://github.com/mjrusso/kettlecorn/blob/main/host/guides/checkpoints.md#restore-generations).
* `VmOptions::checkpointable()` sets the 128 MiB memory limit that Elixir and
  the CLI use for checkpoints by default. `VmOptions::default()` sets
  512 MiB. Capture accepts up to 128 MiB of linear memory, and restore
  requires the memory limit used at capture.
* The launcher supports
  [headless boot checkpoints](https://github.com/mjrusso/kettlecorn/blob/main/host/guides/checkpoints.md#headless-cli)
  and a [control socket](https://github.com/mjrusso/kettlecorn/blob/main/PROTOCOL.md#elixir-launcher-control)
  for Elixir-managed VMs. Set `--restore-timeout` to limit the CLI restore
  command.
* `VmOptions::cache` selects the persistent cache for compiled components
  and checkpoint images. `Runtime::warm_up` uses the same setting. Cached
  checkpoint images can retain guest memory after the VM stops or the
  archive is deleted. Set `VmOptions::cache` to `CacheLocation::Disabled` to
  keep images out of the persistent cache. See
  [cache controls](https://github.com/mjrusso/kettlecorn/blob/main/host/guides/sandbox.md#component-cache).

### Checkpointable VM behavior

* While a checkpoint waits for earlier requests to drain, during capture,
  and while paused, the VM rejects new requests with
  `Error::CheckpointInProgress`. In checkpointable and restored VMs, a
  delivered call keeps its pending slot until the guest replies.
* A capture refusal returns `Error::Checkpoint` and the source keeps
  running. See
  [troubleshooting](https://github.com/mjrusso/kettlecorn/blob/main/host/guides/checkpoints.md#troubleshooting)
  before retrying.

### Runtime and tooling

* `VmOptions` implements `Clone`. `ApplicationCache` remains an alias for
  the newly exported `CacheLocation`.

## 0.4.0

### Upgrading

* Install a protocol 3 runtime with `Runtime::install()` (requires the
  `installer` feature) or replace the runtime in your deployment.
  Rebuild existing application bundles for the new runtime.
* Start from `VmOptions::default()` and assign public fields such as
  `filesystem`. The private `functions` field prevents struct literals
  outside the crate.
* If you match `Error::Boot` from `Runtime::start`, also handle
  `Error::InvalidOptions` for invalid options such as scratch paths and
  `Error::Preparation` for failures such as component compilation.
* `Error::to_string()` shows the top-level error. Use `format!("{error:#}")`
  to include its cause chain.

### New capabilities

* [Compile Mix projects](https://github.com/mjrusso/kettlecorn/blob/main/host/guides/running-applications.md#compiling-mix-projects)
  and their locked Hex dependencies in a guest with `Runtime::compile_project`.
  Use `Runtime::compile` to compile individual Elixir and Erlang source files.
  Both APIs return `Error::Compile` with diagnostics for compiler failures.
* Set `ProjectOptions::download` to `false` to compile offline. Use
  `package_directory` for local tarballs, `packages` for the tarball cache, and
  `cache` for the build cache.
* Use `Vm::reload` to load application code in a running VM. Pass registered
  process names in `ReloadOptions::code_change` to migrate their state. Reload
  requires a writable root. The launcher and guest report rejections through
  `Error::Reload`.
* Set `VmOptions::filesystem` to `Filesystem::ReadOnly { writable_dirs }`
  to restrict guest writes to the scratch directories you list.
* Set `CompileOptions::calls` or `ProjectOptions::calls` to include a call
  report with a build. Use `Runtime::calls` to inspect an existing bundle.
  Reports include imports, literal function references, and selected instructions.
* Resolve Hex dependencies with `Runtime::lock_project` and save the result
  as `mix.lock`. Enable `ProjectOptions::reuse_package_builds` to use cached
  dependency builds when you change only files under `lib/` or `src/`.
* Combine application bundles for one VM with `Runtime::compose_bundles`.
* Count and limit reductions for a guest process and its descendants with
  [`Kettlecorn.Budget`](https://github.com/mjrusso/kettlecorn/blob/main/host/guides/guest-api.md#reduction-budgets).

### Runtime and tooling

* OTP 29.1.3 fixes term decoding bugs that could crash a guest VM.
* Read `memory_growth_denied` in `Stats` or the launcher's termination record
  to see whether Wasmtime denied a request to grow the VM's linear memory.
* When no guest is executing, the launcher stops waking up every 10 ms to
  advance Wasmtime's epoch clock.

## 0.3.0

### Upgrading

* Install a runtime that supports protocol version 2. Rebuild any cooked
  apps for that runtime.
* `VmOptions::network` and `VmOptions::http` now take `NetworkAccess`.
  Replace `false` with `NetworkAccess::Denied` and `true` with
  `NetworkAccess::Any`. Use `NetworkAccess::Only(rules)` to restrict
  destinations to an allowlist.
* `Vm::shutdown` returns a `Shutdown` with final stats and the result.
  Replace `vm.shutdown().await?` with `vm.shutdown().await.result?`.
* Update `EvalOptions` struct literals with `max_reductions: None` or
  `..Default::default()`. Add `reductions` or `..` to exhaustive
  `Evaluation` patterns.
* Update checks for the unregistered host function error to match
  `"no host handler"`. The previous message was `"unknown host function"`.
* Guest HTTP requests now honor the process's proxy settings. Review them
  if you rely on direct connections. When a hostname is allowed by its
  resolved address, the launcher must connect directly.

### New capabilities

* Set `EvalOptions::max_reductions` to limit work per evaluation. Read the
  charged count from `Evaluation::reductions`. When the evaluation exceeds
  the limit, `Evaluation::result` holds a `ScriptError` with kind `reductions`.
* Read live linear memory and fuel consumed with `Vm::stats`. Fuel is
  available when `max_fuel` is set. `Vm::shutdown` returns final stats.
* Set `VmOptions::preload` to `Preload::On` to load modules at boot and
  report subsequent on-demand loads through `VmOptions::late_loads`, when
  configured. `Preload::Strict` also stops the VM on such a load.

### Runtime and tooling

* When the guest cancels a pending host call, the VM drops the callback's
  future and releases its `max_host_calls` slot.
* When guest execution ends, the embedded VM gives buffered guest frames
  and stderr up to one second to drain.
* Install offline with `Runtime::install_from_archive(path)`. On a fresh
  install it verifies the archive against the checksum bundled with the crate.
* Launcher processes share cached compiled code. Each component in the
  old cache is compiled again on first use.

## 0.2.0

Initial experimental Rust release:

* Run untrusted Elixir and Erlang in WebAssembly VMs inside a Rust application.
* Give each VM a private filesystem and configurable memory, execution, and
  lifetime limits. Network access is off by default.
* Evaluate code and capture its result and stdout.
* Call guest GenServers, exchange messages, and expose async Rust functions
  to the guest.
* Prepare the runtime before starting VMs with `Runtime::warm_up`.
* Find an installed runtime with `Runtime::find`, using `KETTLECORN_RUNTIME`
  or the versioned user cache. Enable the `installer` feature to download and
  verify a release with `Runtime::install`.
* Enable the native launcher with the `cli` Cargo feature.
* Add Hello World, Device Monitor, and Pulse Field examples covering basic
  embedding, stateful plugins, and a graphical Elixir-scripted simulation.
