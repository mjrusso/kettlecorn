# Host ⇄ VM stdio protocol

Protocol version 4.
Runtimes and libraries with different protocol versions cannot be used together.

The guest exchanges frames over its stdin and stdout. For Elixir-managed
VMs, the native launcher transports guest output to the host over a
private local socket.

The launcher enables framing for `--framed`, `--save-checkpoint`, and
`--restore-checkpoint` by setting `KETTLECORN_FRAMED=1` in the guest
environment. Ordinary script and IEx runs use raw stdio. The launcher
removes that variable, and the guest drops bridge messages. For example:

```bash
echo world | nix run .#kettlecorn-run -- -e 'IO.puts("hello " <> IO.gets(""))'
```

Bridge failures write a diagnostic to stderr in unframed mode and a `fatal`
frame in framed mode, then exit unsuccessfully. Read and allocation failures
do not become guest stdin EOF.

The launcher reads the runtime's `launch/` files for the guest environment
and emulator arguments. [`nix/runtime.nix`](nix/runtime.nix) defines those
files. The launcher's framing mode determines `KETTLECORN_FRAMED`.

## Framing

Every frame, in both directions, uses this layout:

```
length:u32 (big endian, counts the type byte and the payload) | type:u8 | payload
```

This matches Erlang's `{:packet, 4}` framing, with a type byte before the
payload. The VM sends a `fatal` frame and exits if a host frame exceeds
64 MiB or is cut short. It also exits when stdin is closed. The Elixir host
splits the stream into frames itself so it can enforce `:max_message_size`
(default 64 MiB) before allocating a guest frame.

The embedded Rust client accepts guest frames up to 8 MiB. For frames larger
than 8 MiB and up to 64 MiB, it reads and discards the remaining bytes in
fixed-size chunks, then continues with the next frame. Truncated frames
and lengths above 64 MiB stop the session. Embedded Rust VMs, checkpointable
launcher boots, and checkpoint restores set `KETTLECORN_MAX_GUEST_FRAME_BYTES`
to 8 MiB so guest code can check the same limit. The limit counts the type
byte and payload. Headless CLI restore copies stdout and stderr frames of any
size in chunks. Other frames follow the embedded client's limits.

## Native launcher output transport

Host VMs pass `--output-socket PATH` to the native launcher. The path is in a
private mode-0700 host directory outside the guest root. The launcher listens
there and writes one zero byte to its process stdout when the listener is ready.
The host connects before guest execution starts. Port stdin still carries host
frames; port closure still cancels execution.

Socket output consists of `length:u32` (big endian) followed by at most 65,536
bytes of guest output. These transport records can split guest frames. The
host enforces the record size with `packet_size` and requests one record at a
time with `active: :once`, re-arming only after frame processing. At most one
65,536-byte record awaits processing in the VM mailbox, independently of owner
event budgets and whether an owner exists. Partial guest frames remain subject
to `:max_message_size`.

The host drains socket output through EOF before reporting the launcher's exit
status. The script CLI uses raw stdio without this socket transport.

## VM → host

| type | name          | payload                                                     |
|------|---------------|-------------------------------------------------------------|
| 1    | `stdout`      | bytes the guest wrote to fd 1 (console output)              |
| 2    | `stderr`      | bytes the guest wrote to fd 2                               |
| 3    | `message`     | external term format (ETF), see below                       |
| 4    | `fatal`       | UTF-8 text; the VM is about to exit (e.g. out of memory)    |
| 5    | `send_result` | `id:u32 status:u8` answering a `send` frame                 |

All writes to fd 1 and 2 are wrapped into frames by the compat layer
(`c/src/framing.c`, reached through linker `--wrap`), including `IO.puts`,
logger output, and ERTS diagnostics. This keeps console output separate
from protocol data.

`c/src/framing.c` owns the C frame reader and writer, including the input
length limit and output policy for unframed mode. The bridge handles frame
payloads and message delivery.

`message` frames carry ETF envelopes for guest messages, host calls, and
host-call cancellation notices.

* `Kettlecorn.Host.send/1` sends `%{type: :vm_message, data: term}` through
  `:wasm.send/1`.
* `Kettlecorn.Host.call/3` sends
  `%{type: :host_call, name: name, args: args, reply_to: binary}`.
  The host uses the opaque `reply_to` token as the destination of its reply.
  The reply is `{:ok, value}` or `{:error, reason}` with a binary reason.

With `Kettlecorn.HostCalls` running, `reply_to` targets that process. It
forwards the result to the caller and sends a cancellation notice if
the caller exits with a call pending. The guest discards late replies. Before
the router starts or while it restarts, `reply_to` targets the caller
directly. The caller can receive a late reply in its mailbox, and its
exit sends no cancellation notice.

A caller that times out sends a cancellation notice and returns
`{:error, :timeout}`. If the router stops while the caller waits,
the caller sends the notice and returns `{:error, :interrupted}`. The host
may already have handled the call.
The notice is `%{type: :host_call_cancel, reply_to: binary}` with the
original reply token. Rust and Elixir handlers ignore notices for
calls they no longer track. In Elixir's manual mode, the owner receives
the notice.

Both hosts ignore reply tokens longer than 256 bytes. They can answer
a request whose name is invalid UTF-8 or whose arguments are not a map
with `{:error, "invalid or oversized host call arguments"}`. The Rust
host and Elixir hosts with handlers drop requests that reuse a live
reply token, since a reply would reach the original caller.

`Kettlecorn.reply/3` queues the reply without confirming delivery. A reply
containing an atom absent from the guest's atom table is rejected; the
host receives no delivery error, and the guest call can time out.

The Rust client reads routing fields independently of the argument value.
If it can locate the argument term's boundary and read a valid reply token,
it can reject an undecodable argument with a binary error reason. If the
rejection queue is full, the guest call can time out.

With an advertised frame limit, `Kettlecorn.Host.send/1` and
`Kettlecorn.Host.call/3` return `{:error, :frame_too_large}` locally when
an upper bound on the encoded envelope, plus the frame type byte, exceeds
the frame limit. This size check can reject a term whose actual encoding would fit.
When a limit is advertised, closures and native records are rejected with
`{:error, :frame_too_large}` because the size check cannot traverse their contents.

Kettlecorn events use a separate envelope,
`%{type: :kettlecorn, event: event, ...}`, sent with `:wasm.send_envelope/1`
(`Kettlecorn.Event`), so the host never looks inside a `vm_message`
for them:

| `event` | fields | sent by |
|---|---|---|
| `:boot_ready` | `embedded_api` | `Kettlecorn.Boot`, once the applications have started; `Kettlecorn.Snapshot`, again after a restore |
| `:boot_failed` | | `Kettlecorn.Boot`; the reason goes to stderr and the VM exits |
| `:proxy_reply` | `id`, `result` | `Kettlecorn.Proxy`, answering a call (see below) |
| `:proxy_timeout` | `id` (nonzero u32) | `Kettlecorn.Proxy`, when the wait expires before a call settles in a checkpointable VM |
| `:late_load` | `module` (binary) | `Kettlecorn.Preload`, when the code server loads a module on demand after preload |

The Rust client requires `embedded_api: 1` in `:boot_ready`. Version 1
supports evaluation value limits. When a proxy reply exceeds the advertised
frame limit, the proxy sends `{:error, :frame_too_large}` with the original
request ID. The Elixir host, the CLI, and the Rust library reject a runtime
whose manifest has another protocol version.

Guest envelopes use atom keys. Proxy requests and evaluation options use
string keys because the guest decodes them without creating atoms. User
payloads may contain atoms already loaded in the guest. The host drops
unknown envelope types.

Treat every guest frame as untrusted. Guest code can put arbitrary bytes
into a message frame and forge events from `Kettlecorn.Boot` or
`Kettlecorn.Proxy`. The host decodes them with `Kettlecorn.ETF`, never with
`binary_to_term/1`, and treats an event's contents as data from the guest,
like any reply. A map whose `:__struct__` is an atom arrives as a
`Kettlecorn.Struct`, not as a struct of that module.

`send_result` status: 0 delivered, 1 no such process, 2 the payload could not
be decoded (malformed, or it contains atoms that don't exist in the guest:
payloads are decoded with `ERL_NIF_BIN2TERM_SAFE`), 3 unknown target kind,
4 malformed frame.

## host → VM

| type | name    | payload                                                           |
|------|---------|-------------------------------------------------------------------|
| 16   | `send`  | `id:u32 kind:u8 name_len:u32 name payload_etf`                    |
| 17   | `stdin` | bytes appended to the guest's standard input                      |
| 19   | `stdin_eof` | no payload; reads get `:eof` after queued bytes are consumed |

`send` delivers `{:wasm, payload}` to a guest process. `kind` 0 addresses a
registered name encoded as UTF-8; lookup uses only existing atoms. `kind` 1
addresses a pid: `name` is the ETF of a pid or a `{pid, token}` tuple.
For the tuple form, the delivered message is `{:wasm, {token, payload}}`;
this routes host-call replies. The VM answers every `send` with a
`send_result` frame carrying the same `id`.
The Rust client sends host-call replies with ID 0 and ignores their
`send_result` frames. Other requests use IDs from 1 through `u32::MAX`
without reuse. Once those IDs are used, start a new VM to issue more requests.

Guest PID handles on the host include the originating VM PID. They cannot be
used with another VM; that identity is host metadata and is not sent on the wire.

`kind` 2 addresses a registered name and delivers `{:wasm, {id, payload}}`,
using the enclosing send frame's ID. Calls and casts use this kind to reach
`Kettlecorn.Proxy` (`:kettlecorn_proxy`). A call's payload is:

```elixir
%{"kind" => "call", "target" => name, "request" => term, "proxy_timeout_ms" => ms}
```

The proxy answers with a `:proxy_reply` event carrying the same `id` and a
`result` of `{:ok, reply}` or
`{:error, :noproc | :timeout | :frame_too_large | {:exit, inspected_reason}}`.

In a checkpointable VM, the proxy sends `:proxy_timeout` when
`proxy_timeout_ms` elapses, then waits for the target's reply or exit
before sending `:proxy_reply`. The host releases the caller on timeout
and tracks the request until the terminal reply. In other VMs, the
proxy passes `proxy_timeout_ms` to `GenServer.call/3` and sends a single reply.
An evaluation calls the target `kettlecorn_evaluator` with:

```elixir
{:eval, code, %{
  "timeout_ms" => evaluation_ms,
  "finish_timeout_ms" => finish_ms,
  "binding" => binding,
  "language" => "elixir", # or "erlang"
  "max_reductions" => limit # 1..2^63-1, or :infinity (the default)
}}
```

An evaluation reply includes `"reductions"`, the reductions charged to
the evaluation, its descendants, and output callbacks before the budget
closes. On timeout, the evaluator closes the budget after requesting
termination. When a charge exceeds the limit, the count includes that
charge and the evaluation fails with `"kind" => "reductions"`. Requests
rejected before evaluation receive a `badarg` reply without the count.

The Elixir and Rust clients both use a reply margin of 1,000 ms. For a
finite timeout `t` and reply margin `m`, the budgets in milliseconds are:

| Request | Evaluation | Capture finish | Proxy call | Host deadline |
|---|---|---|---|---|
| Call | | | `t` | `t + m` |
| Evaluation | `t` | `div(m, 2)` | `t + m` | `t + 2*m` |

On the Elixir host, an infinite timeout keeps the evaluation, proxy and host
deadlines infinite. Capture finish remains bounded. The evaluator's timeout
covers evaluation, formatting and result traversal. `finish_timeout_ms`
bounds collecting captured output and acknowledging forwarding. A timeout
or capture failure starts teardown. Descendant cleanup can continue
after the reply; the coordinator kills remaining capture processes at its
cleanup deadline. The proxy and host deadlines bound the caller's wait.
The guest receives these budgets and has no mirrored margin constants.

An evaluator request may also specify `"value_limits" => {terms, depth, bytes}`.
The evaluator includes `"value"` only if the structured result fits the
term and depth limits and the evaluation reply, including captured output,
fits the byte limit. If the evaluator omits `"value"`, it still returns
the inspected result and captured output, which can exceed that byte limit.
Clients should leave room for the enclosing proxy reply and event frame
when choosing these limits.

The C bridge routes the enclosing `send` frame and decodes its ETF payload;
it does not interpret the proxy or evaluation timeout fields.

A cast has no proxy reply. The Rust client waits for the send result that
confirms delivery to the proxy. A cast uses this payload.

```elixir
%{"kind" => "cast", "target" => name, "request" => term}
```

Unread stdin never blocks delivery of other host frames. See the
[architecture guide](host/guides/architecture.md#framed-stdio) for details.

## Live checkpoint requests

The Elixir and Rust hosts and the standalone CLI request capture through
a proxy call to the registered `kettlecorn_snapshot` process. The request
is `{"checkpoint", id}`. The first element is a binary, and `id` is the
outer proxy request's nonzero `u32` ID. Hosts set `proxy_timeout_ms` to
`:infinity` so the proxy waits for the guest's reply even if the host
caller times out.

The guest stops accepting new guest-to-host calls: `Kettlecorn.Host.call/3`
returns `{:error, :checkpoint_preparing}` without sending a frame. It then
passes the ID to the launcher through the `snapshot-live-preflight` import in
`c/snapshot/world.wit`. The launcher accepts only the active request ID
at an idle frame boundary. The guest refuses capture if a write failure has
made its frame positions unusable. After a successful capture, the
controller replies when the VM resumes.

| Reply | Meaning |
|---|---|
| `:released` | Capture succeeded and the source resumed |
| `:restored` | The controller is running in a restored copy that cannot take checkpoints; the controller then stops |
| `:restored_checkpointable` | The controller is running in a restored copy that can take checkpoints |
| `{:error, :capture_refused}` | Parking or capture failed |
| `{:error, :checkpoint_busy}` | Another checkpoint is in progress, or the ID is invalid |
| `{:error, :host_calls_pending}` | Guest-to-host calls did not finish within 5 seconds |
| `{:error, :interrupted_host_call}` | A guest-to-host call timed out, was interrupted, or lost its caller, and no earlier reply reported it. The next request can succeed |
| `:unavailable` | The VM cannot take checkpoints: `:wasm.snapshot_request/1` could not start parking (for example, the VM is unframed), or the worker roster exceeded capacity |

A VM whose worker roster exceeds capacity keeps running and reports
`:unavailable` from `:wasm.snapshot_status/0`. The controller is the
`kettlecorn_snapshot` GenServer (`guest/lib/kettlecorn/snapshot.ex`). After
either restored reply it sends `:boot_ready` again. Elixir and embedded Rust
clients ignore the reply to the capture request in a restored copy and
allocate new request IDs above the captured ID. The Elixir host reads that
ID from `ready`; embedded Rust reads it from the archive.

### Elixir launcher control

A framed launcher started with `--live-control PATH` binds a second Unix
socket before announcing output readiness. The path is in the same private
mode-0700 host directory as the output socket. The launcher accepts the
output socket first and then exactly one control connection; the guest
starts only after both are accepted.

The socket carries big-endian 32-bit lengths followed by JSON objects of at
most 8 KiB. Each object has a string `type`. `id`, `input` and `output` are
JSON integers, `hold` is a boolean, and `path`, `digest` and `reason` are
strings. Every message except `ack` carries an `id`; only `ready` may carry
zero. The launcher stops the VM if the control connection closes or a
command is malformed, for example a zero ID, a missing or unknown field, an
unknown type, or a body over 8 KiB. Guest frames continue to use
the normal transport.

| Type | Sender | Fields | Meaning |
|---|---|---|---|
| `ready` | launcher | `id` | Sent once the guest is prepared, including archive import and compilation for a restore. `id` is the last captured request ID, or zero for an ordinary boot. Do not bound the wait for it by a connection timeout: a restore can take as long as compilation |
| `arm` | host | `id`, `path`, `hold` | Prepare to capture for the checkpoint call with proxy request ID `id` and write the archive to the absolute `path` |
| `armed` | launcher | `id` | The launcher accepted `arm` |
| `ack` | host | `input`, `output` | The host's frame positions: `input` counts bytes of complete frames the host has written to guest stdin, and `output` bytes of complete frames it has read from guest stdout, both including length prefixes |
| `settle` | host | `id` | The guest's reply to the checkpoint call, or a delivery failure, arrived before an archive result |
| `saved` | launcher | `id`, `digest` | The archive is written; `digest` is its SHA-256 as 64 hexadecimal digits |
| `failed` | launcher | `id`, `reason` | `arm`, capture, the write, or `resume` failed |
| `resume` | host | `id` | Release a source paused with `hold: true` |
| `abort` | host | `id` | Cancel the save with this ID and release any matching pause |

The launcher rejects `arm` with `failed` and reason `arm_rejected` unless
`id` is greater than the `ready` ID and every earlier accepted `arm` ID, no
capture, write, or pause is active, and `path` is absolute.

The launcher ignores `ack` unless a capture is armed. `arm` clears earlier
positions. The host may send `ack` more than once; each replaces the last,
and a change cancels an approval that the launcher has not yet used. Socket
record headers and control messages are outside the positions.

A save runs in this order:

1. The host stops admitting new requests, waits for admitted requests to
   settle, and sends `arm`.
2. The launcher replies `armed`. The host sends the `{"checkpoint", id}`
   call over the normal transport and sends `ack` once frame parsing,
   input, and host calls have settled. From then on the host admits no new
   requests until the guest replies to that call or the transport ends,
   even if the caller of the save times out or exits.
3. The launcher captures when the guest's positions match the host's. It
   then writes the archive and sends one result for the `arm`: `saved`, or
   `failed` with reason `open_resources` (the guest held WASI resources),
   `capture_refused`, `destination_exists`, or `write_failed`. If `settle`
   arrives before the capture produced an image, the launcher sends `failed`
   with reason `capture_refused`. The Elixir host replaces that reason with
   the guest's `host_calls_pending` or `interrupted_host_call` refusal when
   the guest replied with one.
4. Without `hold`, the source resumes after capture and the guest replies
   `:released`. With `hold: true`, the source stays paused after `saved`
   until the host sends `resume` or `abort`; the guest replies `:released`
   once it resumes. A failed write releases the source.

`resume` for an ID that is not paused gets `failed` with reason
`not_paused`. A successful `resume` gets no reply. `abort` gets no reply:
during capture it cancels the attempt, releases any pause, and suppresses
the result; during the write it suppresses the result and releases any
pause, but the write can still publish the archive and the launcher rejects
`arm` until that write finishes.

## Reloading application code

A reload calls the target `kettlecorn_reloader` with the files under
`lib/<app>/`, keyed by their paths relative to the application directory.
The Rust library checks `kettlecorn.json` for both clients before building
the request.

```elixir
{:reload, %{
  "applications" => %{"app" => %{"ebin/Elixir.Mod.beam" => bytes}},
  "purge" => "soft", # or "hard"
  "code_change" => ["registered_name"]
}}
```

On success:

```elixir
{:ok, %{
  "loaded" => loaded_modules,
  "removed" => removed_modules,
  "unchanged" => unchanged_module_count,
  "migrated" => migrated_processes
}}
```

The guest returns failures as `{:error, %{"reason" => reason, "details" => details}}`.
The contents of `details` depend on the reason.

- Application names for `"protected_application"`.
- Module names for `"module_conflict"`, `"invalid_modules"`,
  `"old_code_in_use"`, and `"not_loaded"`.
- Registered process names for `"no_process"`, `"not_suspended"`,
  `"code_change_failed"`, and `"not_resumed"`.
- An empty list for `"invalid_request"`.

A write failure returns
`{:error, %{"reason" => "not_written", "message" => message}}` with a string
describing the error.

The guest checks ownership against its protected inventory and live code.
The launcher reports an incompatible bundle as a `reload_rejected` JSON report
with reason `"incompatible_bundle"` and an empty `details` list. After reading a
compatible bundle, the launcher writes the ETF payload to `--output` and prints
`{"outcome":"reload_request"}` on stdout. Rust's `protocol` module
builds the proxy call for both the embedded client and the launcher. Elixir
adds the request ID and sends the frame to the VM. Reload does not apply the
bundle's entrypoint or `sys.config`.

Elixir reload requests share the 64 MiB host frame limit. The embedded Rust
client limits its request frames to 8 MiB. Both limits include the request
envelope.

## Cooked applications

`/app/kettlecorn.json` records `protocol` (an integer), `otp` (the compiler's
OTP major release string), and `elixir` (its exact version string). The map
must contain exactly these three fields with matching values. The host checks
the original bundle against the runtime manifest before copying.
`Kettlecorn.Boot` checks the copied metadata inside the guest before adding
application code paths or loading configuration.
The guest's runtime manifest is available at `/manifest.json`.

`/app/sys.config` contains Erlang configuration terms, each
terminated by a period. The guest applies them in file order before starting
the entry application. Composed bundles can include multiple terms to
preserve the configuration order of their inputs.

## Native root population

On a fresh boot, both entrypoints run
`kettlecorn-launch --prepare-root --runtime DIR --root NEW` before execution.
On a checkpoint restore, the launcher extracts the private root from the
archive instead. The native operation copies `runtime/root`, dereferences
source symlinks, and makes copies writable. It refuses existing destinations or
roots inside the runtime and removes newly created roots on failure.

`--app-dir DIR` overlays the cooked bundle at `/app`. `--certificates FILE`
installs the selected PEM bytes at the runtime's `KETTLECORN_CACERTFILE` path.
Elixir selects host certificates; `bin/kettlecorn-run` discovers its host bundle. Neither
entrypoint reads launch configuration to find the guest certificate location.
`--copy-dir SOURCE GUEST_PATH` and `--copy-file SOURCE GUEST_PATH` stage extra
code and scripts at declared absolute guest paths. Destinations cannot escape
the private root. Root population starts no engine or guest.

## Launcher stats

With `--stats PATH`, the launcher creates `PATH` (mode 0600) before the guest
starts and maps it. Host VMs put it in the private VM directory, outside the
guest root. The file holds three little-endian `u64` words:

| Offset | Value |
|---|---|
| 0 | fuel consumed, including boot; 0 unless `--fuel` is set |
| 8 | linear memory in bytes |
| 16 | checksum: `mix(fuel ^ mix(memory))` |

`mix` is the SplitMix64 finalizer, with wrapping 64-bit arithmetic:

```text
z = (z ^ (z >> 30)) * 0xbf58476d1ce4e5b9
z = (z ^ (z >> 27)) * 0x94d049bb133111eb
z ^ (z >> 31)
```

For fuel 123 and memory 456, the checksum is `0x2481f22f5c03602e`. A new file
is all zeros, which is a valid record.

The launcher updates the file when the guest calls the host, on every epoch
tick while it runs, and when the execution ends. Memory growth appears once
Wasmtime has allocated it. The termination record carries the final values.
Read all 24 bytes at once and verify the checksum. Retry on a mismatch
because an update may have overlapped the read.

## Launcher termination

With `--stderr PATH`, the native launcher atomically writes a UTF-8 JSON
object to `PATH.stopped` after execution ends. The Elixir host puts this
file outside the guest root and uses it to confirm the private root can
be removed. The `outcome` field and its associated fields are:

```json
{"outcome":"exited","code":0}
{"outcome":"cancelled"}
{"outcome":"timeout"}
{"outcome":"out_of_fuel"}
{"outcome":"failed"}
```

Every record also has `"memory"`, the guest's final linear memory in bytes,
and `"memory_growth_denied"`, a boolean that records whether Wasmtime refused
a request to grow linear memory. When `--fuel` is set, `"fuel_consumed"`
records the final fuel count.

```json
{"outcome":"out_of_fuel","fuel_consumed":1000000000,"memory":67108864,"memory_growth_denied":false}
```

`exited` carries the guest exit code (or a launcher argument/signal exit code).
`cancelled` confirms cancellation through the input port. Both exit code zero
and cancellation map to `:normal` on the host. Timeout and fuel exhaustion map
to `:timeout` and `:out_of_fuel`. Other exits and failures retain diagnostics in
`{:exit_status, code, stderr_prefix}`. If the record is missing or invalid, the
host uses the process exit status; stderr never determines the outcome. Guest
fatal frames retain priority over launcher outcomes.

Unexpected traps and setup errors produce `failed`, with diagnostics written to
stderr. Only the first 4096 diagnostic bytes are retained by the host. The Rust
library returns `ExecutionOutcome`, including the original error for `Failed`;
it classifies Wasmtime fuel and interruption traps by type.
