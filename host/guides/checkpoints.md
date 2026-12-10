# Checkpoints

## Live checkpoints

A live checkpoint saves a running VM's memory and private root. Capture
waits for requests to the guest and callbacks to the host to finish.
In Elixir, start the VM with `checkpointable: true`. Call
`Kettlecorn.save_checkpoint/3` to save and continue, or
`Kettlecorn.pause_and_save_checkpoint/3` to save and keep the source paused.
For the embedded Rust API, see [Live checkpoints in Rust](https://github.com/mjrusso/kettlecorn/blob/main/rust/README.md#live-checkpoints).

Run the examples from a Mix project that depends on Kettlecorn. Install the
runtime with `mix kettlecorn.install --dir .kettlecorn-runtime` and create a
private archive directory with `mkdir -m 700 checkpoints`.

```elixir
path = "checkpoints/service.kc"
options = [runtime: ".kettlecorn-runtime", max_memory: 128 * 1024 * 1024]

{:ok, source} = Kettlecorn.start([checkpointable: true] ++ options)
{:ok, digest, pause} = Kettlecorn.pause_and_save_checkpoint(source, path)
:ok = Kettlecorn.resume_checkpoint(pause)

generation = 0
{:ok, copy} = Kettlecorn.start([checkpoint: {path, digest, generation}] ++ options)

Kettlecorn.stop(copy)
Kettlecorn.stop(source)
```

`Kettlecorn.resume_checkpoint/1` releases a paused source. The source also
resumes if the caller that paused it exits or the archive write fails. The
VM's lifetime limit continues while it is paused. You can stop it during the
pause.

## Boot checkpoints

Restores of a boot checkpoint reuse the loaded code, atom table, and
application state. `save_boot_checkpoint/2` requests capture after startup
reports ready. This example uses the runtime and bundle from
[Cooking Mix applications](running-applications.md#cooking-mix-applications)
and the private `checkpoints` directory from [Live checkpoints](#live-checkpoints).

```elixir
path = "checkpoints/baseline.kc"
options = [runtime: ".kettlecorn-runtime", preload: true, max_memory: 128 * 1024 * 1024]
{:ok, digest} = Kettlecorn.save_boot_checkpoint(path, [app: "_kettlecorn"] ++ options)

{:ok, first} = Kettlecorn.start_link([checkpoint: {path, digest, 1}] ++ options)
{:ok, second} = Kettlecorn.start_link([checkpoint: {path, digest, 2}] ++ options)
```

Supply `:handlers` or `:handler` to answer boot-time host calls. A restored
VM can use different callbacks.

## Restoring

### Restore requirements

Keep archives private because they contain guest memory and files. Supply
the expected SHA-256 digest through trusted host configuration. Match the
runtime build, platform, effective guest arguments and environment, filesystem
access, network grants, preload mode, and guest memory, fuel, and lifetime
limits. Omit `:app` and `:cacerts` when restoring. The archive supplies the application, private root, and any guest
CA certificates copied at capture.
You can change host callbacks and output routing when restoring in Elixir
or Rust. The destination can also choose its boot timeout and
pending-request limit. Copies restored in Elixir or Rust can take further
checkpoints.
Keep the original runtime available for archives you still need to restore.

To import an Elixir or CLI archive into embedded Rust, use launch settings
that `VmOptions` supports. See
[portable checkpoints in Rust](https://github.com/mjrusso/kettlecorn/blob/main/rust/README.md#portable-checkpoints).

### Restore generations

Reserve a generation from 0 through 4,194,303 before each restore attempt.
Use each generation once across all archives descended from the same original
VM, including checkpoints saved by restored VMs. Record reservations in
durable storage shared by every host that restores related archives.

Restored VMs using distinct generations allocate new BEAM references and
unique integers from disjoint ranges. Values already in the archive keep their
identities. Copies restored from the same archive can contain identical PIDs.
Use each PID with the VM that returned it.

### During capture

During capture or a pause, the VM rejects requests with
`{:error, :checkpoint_in_progress}` and discards casts. It queues stdin
until it can resume delivery. Exceeding the
[input limits](sandbox.md#input-and-pending-requests) stops the VM with
`:input_queue_full`.

The host tracks a delivered call until the guest replies, even after the
caller times out or exits. If the capture deadline expires while Elixir
is waiting for those calls, it returns `{:error, :requests_unsettled}`.
Rust can return `Error::RequestsUnsettled` during the same wait. Each call
that never gets a reply keeps a slot. Repeated calls to a stuck target can
exhaust `max_pending_requests`. Stop the VM to free those slots.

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
milliseconds as their third argument. The default, 30,000, covers draining
requests, capture and writing. If the host has already sent the checkpoint request
when the timeout expires, new VM requests can still return
`{:error, :checkpoint_in_progress}` until the guest replies.

A write in progress can still publish the archive after `{:error, :timeout}`.
The launcher releases any pause and rejects new saves until the writer
finishes. Retry with a new path because saving never overwrites an archive.

### Time, randomness, and side effects

Monotonic time resumes from the saved reading, and system time follows
the destination's wall clock. Automatically seeded `:rand` generators
reseed in each restored copy. Explicit seeds and generator state that the
application holds are preserved. See
[controlled inputs](sandbox.md#controlled-inputs) for repeatable draws.

Each restored copy continues from the same state, so every copy may repeat
the source's calls to external services. Coordinate those calls if only one
copy should make them.

### Capture limits

If capture hits one of these limits, it fails and the source keeps running.

- Guest memory must fit within 128 MiB. Set `max_memory: 128 * 1024 * 1024`
  in Elixir to enforce the capture limit during execution. Elixir defaults to
  512 MiB.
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

| Symptom | What to check |
|---|---|
| `{:error, {:vm_down, :boot_timeout}}` when restoring | Check `:boot_timeout`. Preparing an image on a cache miss can take longer than restoring from a cached image. |
| `:checkpointing_disabled` when saving | The VM was started without `checkpointable: true`. Start a new VM with that option, or restore one from an archive. |
| `:checkpoint_unavailable` when saving | An unknown or undecodable guest frame disabled saves for this VM. Start a fresh checkpointable VM to save another checkpoint. |
| `{:checkpoint_failed, :host_calls_pending}` when saving | A guest call to the host was still pending after five seconds. Retry after it finishes. |
| `{:checkpoint_failed, :interrupted_host_call}` when saving | A guest call to the host timed out, raised, or lost its caller, and no earlier save reported it. The host may still have acted on it. Check its outcome, then retry; the next attempt can succeed. |
| `{:checkpoint_failed, :open_resources}` when saving | The guest held open files, sockets, or HTTP requests. Close them, then retry. |
| `{:checkpoint_failed, :capture_refused}` when saving | Check the other [capture limits](#capture-limits), including the memory and worker limits. |
| `:requests_unsettled` when saving | A call to the guest was still pending at the checkpoint deadline. Wait for the guest's reply before retrying. Stop the VM if a stuck target has exhausted request capacity. |
| `{:checkpoint_failed, :destination_exists}` when saving | An archive already exists at the destination. Use a new path. |
| `{:checkpoint_failed, :write_failed}` when saving | The launcher could not write the archive. Check the destination directory and available disk space. |
| A restore stops with `:vm_down` and the diagnostic mentions `checkpoint payload digest` | The digest does not match the archive, or the archive is damaged. Check where the digest came from, or copy the archive again. |
| A restore stops with `:vm_down` and the diagnostic mentions `checkpoint runtime identity differs` | The runtime build or launch settings differ from capture. Match the [restore requirements](#restore-requirements). |
