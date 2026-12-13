# Checkpoints

A checkpoint is a VM's saved memory and filesystem state. An archive file
holds the guest memory and the private root, the VM's private copy of the
runtime's filesystem. Saving a checkpoint returns the archive's SHA-256
digest. The VM that was saved is the source. Restoring the archive starts a
new VM, called the restored VM, that continues from the saved state. An
archive restore takes the digest from trusted configuration and a
[restore generation](#restore-generations). In Rust, a checkpoint captured
in the same process can also be restored from its `PreparedCheckpoint`,
which takes only a generation.

A [live checkpoint](#live-checkpoints) saves a running VM. A
[boot checkpoint](#boot-checkpoints) captures a VM after startup reports
ready. Restores reuse that state and skip startup. `kettlecorn-run` can also
save and restore boot checkpoints.

## Live checkpoints

In Elixir, start the VM with `checkpointable: true`. Call
`Kettlecorn.save_checkpoint/3` to save and continue, or
`Kettlecorn.pause_and_save_checkpoint/3` to save and keep the source paused.
Capture waits for requests to the guest and callbacks to the host to
finish. For the embedded Rust API, see
[Live checkpoints in Rust](https://github.com/mjrusso/kettlecorn/blob/main/rust/README.md#live-checkpoints).

Run the examples from a Mix project that depends on Kettlecorn. Install the
runtime with `mix kettlecorn.install --dir .kettlecorn-runtime` and create a
private archive directory with `mkdir -m 700 checkpoints`.

```elixir
path = "checkpoints/service.kc"
options = [runtime: ".kettlecorn-runtime"]

{:ok, source} = Kettlecorn.start([checkpointable: true] ++ options)
{:ok, digest, pause} = Kettlecorn.pause_and_save_checkpoint(source, path)

generation = 0
{:ok, restored} = Kettlecorn.start([checkpoint: {path, digest, generation}] ++ options)
:ok = Kettlecorn.resume_checkpoint(pause)

Kettlecorn.stop(restored)
Kettlecorn.stop(source)
```

Pause when the source must not change until you have started restored VMs
or examined the archive. `Kettlecorn.resume_checkpoint/1` releases a paused
source. The source also resumes if the caller that paused it exits or the
archive write fails. Time spent paused counts against the VM's lifetime
limit. You can stop it during the pause.

## Boot checkpoints

Restores of a boot checkpoint reuse the loaded code, atom table, and
application state. `save_boot_checkpoint/2` requests capture after startup
reports ready. This example uses the runtime and bundle from
[Cooking Mix applications](running-applications.md#cooking-mix-applications)
and the private `checkpoints` directory from [Live checkpoints](#live-checkpoints).

```elixir
path = "checkpoints/baseline.kc"
options = [runtime: ".kettlecorn-runtime", preload: true]
{:ok, digest} = Kettlecorn.save_boot_checkpoint(path, [app: "_kettlecorn"] ++ options)

{:ok, first} = Kettlecorn.start_link([checkpoint: {path, digest, 1}] ++ options)
{:ok, second} = Kettlecorn.start_link([checkpoint: {path, digest, 2}] ++ options)
```

Supply `:handlers` or `:handler` to answer boot-time host calls. A restored
VM can use different callbacks.

### Headless CLI

Elixir and the CLI can restore each other's boot checkpoints when the
[restore requirements](#restore-requirements) are met.

Use `kettlecorn-run` for a headless application that can run without host
callbacks. Restore requires `--checkpoint-digest` and
`--checkpoint-generation`. Use a generation not used before in the archive's
lineage.

```sh
cli_digest=$(.kettlecorn-runtime/bin/kettlecorn-run --runtime .kettlecorn-runtime \
  --app _kettlecorn --preload on \
  --save-checkpoint checkpoints/cli-baseline.kc)
.kettlecorn-runtime/bin/kettlecorn-run --runtime .kettlecorn-runtime \
  --preload on \
  --restore-checkpoint checkpoints/cli-baseline.kc --checkpoint-digest "$cli_digest" \
  --checkpoint-generation 3
```

`mix kettlecorn.run` accepts the same flags. To select a runtime with it,
put `--runtime DIR` first.

With `--save-checkpoint`, stdout carries only the archive's hex SHA-256
digest and a newline, guest stdout is discarded, and guest stderr goes to
stderr. After printing the digest, the command gives pending guest stderr
up to 100 ms to reach stderr, then drops the rest. Restore resumes with fresh stdin, stdout and stderr.
Guest host calls receive `{:error, "no host handler"}` after restore. The
restored application runs until it exits, its remaining lifetime runs out,
or `--restore-timeout` expires.

`--checkpoint-timeout` defaults to `30s` and covers guest startup, capture,
archive writing, and digest delivery. Root staging happens before the timer
starts.

`--timeout` is one of the resource limits that restore must match. When
saving, it bounds the VM's lifetime, including component preparation and
capture. When restoring, pass the same value. The restored guest gets only
the lifetime that remained at capture.

`--restore-timeout` starts after the launcher loads the runtime. It bounds
archive import, image preparation, guest execution, and writing the
remaining output. Image
preparation takes longer on a host without a cached image. The remaining
lifetime from the archive starts after image preparation, before Wasmtime
instantiates the restored guest. Without `--restore-timeout`, archive import,
image preparation, and output draining after a normal guest exit have no
command deadline.

A save that times out during writing can leave a partial file with a
`.tmp` prefix in the archive's directory or a complete archive whose
digest was never printed. Once the command exits, remove its temporary
file if present and retry with a new archive path.

Use Elixir to restore an archive captured with custom `:schedulers`, `:apps`,
`:code_paths`, `:env`, or `:emulator_flags` settings. The `kettlecorn-run`
wrapper cannot set those options.

To restore a compatible Elixir archive in the CLI, encode the 32-byte digest
with `Base.encode16(digest, case: :lower)`. Set `elixir_digest` in the shell
to that hex value, then run:

```sh
.kettlecorn-runtime/bin/kettlecorn-run --runtime .kettlecorn-runtime \
  --preload on \
  --restore-checkpoint checkpoints/baseline.kc --checkpoint-digest "$elixir_digest" \
  --checkpoint-generation 4
```

To restore a CLI archive in Elixir, set `cli_digest_hex` to the hex digest
saved as `cli_digest` in the shell example above.

```elixir
digest = Base.decode16!(cli_digest_hex, case: :mixed)

{:ok, restored} =
  Kettlecorn.start_link(
    checkpoint: {"checkpoints/cli-baseline.kc", digest, 5},
    runtime: ".kettlecorn-runtime",
    preload: true
  )
```

A VM restored by `kettlecorn-run` cannot take further checkpoints; VMs
restored in Elixir or Rust can. For archives created with the embedded Rust
API, see
[portable checkpoints in Rust](https://github.com/mjrusso/kettlecorn/blob/main/rust/README.md#portable-checkpoints).

## Restoring

### Restore requirements

Keep archives private because they contain guest memory and files. The
[component cache](sandbox.md#component-cache) can retain compiled images of
that memory after a restore. Supply
the expected SHA-256 digest through trusted host configuration. Restore
with the runtime build and platform that captured the archive. Match the
launch settings used at capture.

- guest arguments and environment: `:schedulers`, `:apps`, `:code_paths`,
  `:env`, and `:emulator_flags` in Elixir
- filesystem access and network grants. Supply writable directories and
  network and HTTP allowlist rules in the same order as at capture.
- preload mode
- guest memory, fuel, and lifetime limits

For an archive captured without a linear memory limit, pass
`--max-memory unlimited` when restoring from the CLI. This matches an
explicit `--max-memory unlimited` at capture, or `max_memory: None` in Rust.
Elixir requires a positive `:max_memory`. Restore unlimited-memory archives
with the CLI or Rust.

The archive supplies the application, the private root, and any guest CA
certificates copied at capture. In Elixir, passing `:app` with `:checkpoint`
fails the start and `:cacerts` is ignored. The CLI rejects `--app` and
`--cacertfile` with `--restore-checkpoint`. You can change host callbacks
and output routing when restoring in Elixir or Rust. The destination can
also choose its boot timeout and pending-request limit. Keep the original
runtime available for archives you still need to restore.

Embedded Rust can import Elixir and CLI archives if `VmOptions` can
reproduce their launch settings. `VmOptions` has no equivalent of
`:schedulers`, `:apps`, `:code_paths`, `:env`, or `:emulator_flags`, so Rust
cannot import an archive captured with any of them changed from its default;
restore it with the Elixir API using the same options. See
[portable checkpoints in Rust](https://github.com/mjrusso/kettlecorn/blob/main/rust/README.md#portable-checkpoints).

### Restore generations

Reserve a generation from 0 through 4,194,303 before each restore attempt.
Use each generation once across all archives descended from the same original
VM, including checkpoints saved by restored VMs. Record reservations in
durable storage shared by every host that restores related archives.
The fork search example's
[`ForkSearch.Generations`](https://github.com/mjrusso/kettlecorn/blob/main/examples/fork_search/lib/fork_search/generations.ex)
allocates generations in one process during a search. Replays reserve
generations with exclusive files in the failure directory, starting at the
search's recorded watermark.

Restored VMs using distinct generations allocate new BEAM references and
unique integers from disjoint ranges. Values already in the archive keep their
identities. Copies restored from the same archive can contain identical PIDs.
Use each PID with the VM that returned it.

## During capture

From the start of a save until it finishes, and while the source is
paused, the VM rejects requests with `{:error, :checkpoint_in_progress}`
and discards casts. It queues stdin until it can resume delivery. Exceeding
the [input limits](sandbox.md#input-and-pending-requests) stops the VM with
`:input_queue_full`.

Capture waits for every pending request, including `eval/3` and
`send/4`, to finish. The host tracks each `call/4` request the guest has
received until the guest replies, even after the caller times out or
exits. In Elixir, `eval/3` is a `call/4` request: if the capture deadline
expires while one is pending, the save returns
`{:error, :requests_unsettled}`, and if only `send/4` requests are pending,
it returns `{:error, :timeout}`. In Rust, capture returns
`Error::RequestsUnsettled` if any admitted eval, call, or cast is still
pending at the deadline. Because a `call/4` request
[keeps its slot until the guest replies](#differences-in-checkpointable-vms),
repeated calls to a stuck target can exhaust `max_pending_requests`. Stop
the VM to free those slots.

During an Elixir save, the host checks for pending callbacks five seconds
after the save starts if it is still waiting to arm capture. Once the guest
receives the capture request, it starts a separate five-second wait for its
pending `Kettlecorn.Host.call/3` calls. Either check can fail the save with
`{:checkpoint_failed, :host_calls_pending}`.

If a guest call to the host timed out, was interrupted, raised, or lost its
caller, the next save that gets past waiting for pending calls fails with
`{:checkpoint_failed, :interrupted_host_call}`. A save refused earlier for
another reason, such as `:host_calls_pending`, leaves that failure for a
later attempt. Once a save reports it, the next attempt can succeed. The
source keeps running after either refusal.

`save_checkpoint/3` and `pause_and_save_checkpoint/3` take a timeout in
milliseconds as their third argument. The default, 30,000, covers waiting
for requests and host calls to finish, capturing, and writing the archive.
If capture has already started when the timeout expires, new requests and
saves can still return `{:error, :checkpoint_in_progress}` until the guest
finishes the checkpoint.

A write in progress can still publish the archive after
`{:error, :timeout}`. The VM resumes if it was paused, and further saves
return `{:checkpoint_failed, :arm_rejected}` until that write finishes.
Retry with a new path because saving never overwrites an archive.

## Differences in checkpointable VMs

VMs started with `checkpointable: true`, and VMs restored from a
checkpoint, differ from ordinary VMs:

- A `call/4` request keeps its `max_pending_requests` slot until the guest
  replies, even after a timeout or caller exit.
- The guest checks `Kettlecorn.Host.send/1` messages, host calls, and proxy
  replies against an 8 MiB frame limit. Rejected payloads fail with
  `{:error, :frame_too_large}`, even when the host's `:max_message_size` is
  higher. Console output follows the receiving transport's limits.
- After the guest receives a checkpoint request, new `Kettlecorn.Host.call/3`
  calls return `{:error, :checkpoint_preparing}` until the attempt finishes.
- Starting or restoring the VM fails if an explicitly configured
  `cache_dir` is unusable while `compile_cache` is `true`. Ordinary VMs
  compile in memory instead.

## Time, randomness, and side effects

Monotonic time resumes from the saved reading, and system time follows
the destination's wall clock. Automatically seeded `:rand` generators
reseed in each restored VM. Explicit seeds and generator state that the
application holds are preserved. See
[controlled inputs](sandbox.md#controlled-inputs) for repeatable draws.

Each restored VM continues from the same state, so every restored VM may
repeat the source's calls to external services. Coordinate those calls if
only one VM should make them.

## Capture limits

If capture hits one of these limits, it fails and the source keeps running.

- Capture accepts up to 128 MiB of guest linear memory. Elixir (with
  `:checkpointable` or `:checkpoint`) and the CLI (with `--save-checkpoint`
  or `--restore-checkpoint`) default to that limit. In Rust, use
  `VmOptions::checkpointable()` to select it. Other VMs default to 512 MiB in
  Elixir and Rust and to no limit in the CLI.
- Close open files, sockets, and HTTP requests before capture. Elixir
  reports them as `{:checkpoint_failed, :open_resources}`.
- The VM can register at most 64 workers for capture, including schedulers
  and other emulator threads. A VM that exceeds this limit can still run.
- The private root can hold up to 16,384 entries and 256 MiB of file data.
  It accepts directories and regular files with a single link. Each path
  inside the archive can be up to 4,096 bytes. Files need owner read and
  write permission. Directories also need owner execute permission. Setuid,
  setgid, and sticky bits are rejected.

## Troubleshooting

When the launcher exits with an archive diagnostic, Elixir returns
`{:error, {:vm_down, {:exit_status, status, diagnostic}}}`. The diagnostic
holds the start of the launcher's stderr. The CLI prints the diagnostic
to stderr.

| Symptom | What to check |
|---|---|
| `{:error, {:vm_down, :boot_timeout}}` when restoring | Check `:boot_timeout`. Preparing an image on a cache miss can take longer than restoring from a cached image. |
| `:checkpointing_disabled` when saving | The VM was started without `checkpointable: true`. Start a new VM with that option, or restore one from an archive. |
| `:checkpoint_unavailable` when saving | The host could not decode a guest message: it was malformed, unrecognized, or exceeded the `:max_message_size` decoding budget. Saves fail for the rest of this VM's life. Start a fresh checkpointable VM to save another checkpoint. |
| `{:checkpoint_failed, :host_calls_pending}` when saving | A guest call to the host was still pending after five seconds. Retry after it finishes. |
| `{:checkpoint_failed, :interrupted_host_call}` when saving | A guest call to the host timed out, raised, or lost its caller, and no earlier save reported it. The host may still have acted on it. Check its outcome, then retry; the next attempt can succeed. |
| `{:checkpoint_failed, :open_resources}` when saving | The guest held open files, sockets, or HTTP requests. Close them, then retry. |
| `{:checkpoint_failed, :capture_refused}` when saving | Check the other [capture limits](#capture-limits), including the memory and worker limits. |
| `:requests_unsettled` when saving | A call to the guest was still pending at the checkpoint deadline. Wait for the guest's reply before retrying. Stop the VM if a stuck target has exhausted request capacity. |
| `{:checkpoint_failed, :destination_exists}` when saving | An archive already exists at the destination. Use a new path. |
| `{:checkpoint_failed, :write_failed}` when saving | The launcher could not write the archive. Check the destination directory and available disk space. |
| `{:checkpoint_failed, :arm_rejected}` when saving | An earlier save's archive write is still running. Wait for it to finish, then retry with a new path. |
| `:request_ids_exhausted` when saving or sending a request | The VM has used every request ID. Start a new VM. |
| `:checkpoint_control_too_large` when saving | The archive path is too long for the launcher's control message. Use a shorter path. |
| `{:checkpoint_failed, :not_paused}` when resuming | The launcher no longer holds the pause. The VM stays paused and the handle remains valid; retry, or stop the VM. |
| `:unknown_checkpoint` when resuming | The handle does not match the paused VM, for example because it already resumed. |
| A restore fails and the diagnostic mentions `checkpoint payload digest` | The digest does not match the archive, or the archive is damaged. Check where the digest came from, or copy the archive again. |
| A restore fails and the diagnostic mentions `checkpoint runtime or launch settings differ from capture` | The runtime build or launch settings differ from capture, or the file is not the archive you expected. Match the [restore requirements](#restore-requirements) and check the archive path. |
| A restore fails and the diagnostic mentions `unsupported checkpoint format` | The file may use a different archive format or have a damaged header. Check the archive path and use the runtime build that captured it. |
