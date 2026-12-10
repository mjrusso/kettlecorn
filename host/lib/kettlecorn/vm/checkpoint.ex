defmodule Kettlecorn.VM.Checkpoint do
  @moduledoc false

  alias Kettlecorn.LiveCheckpoint
  alias Kettlecorn.Protocol
  alias Kettlecorn.VM.Checkpoint.Control

  defmodule Caller do
    @moduledoc false
    @enforce_keys [:from, :monitor, :timer]
    defstruct [:from, :monitor, :timer]
  end

  # `status` is :idle or one of the structs below. A capture goes Drain -> Arm
  # (arm sent to the launcher) -> Capture (checkpoint frame sent to the guest)
  # -> :idle, or -> Paused when `hold` is set and the archive is saved. Resume
  # returns a Paused VM to :idle, or to Paused if the launcher reports a
  # failure. Releasing waits for the guest's checkpoint reply after the host
  # stopped waiting for it: a capture or resume was cancelled (timeout, caller
  # exit, or a malformed guest frame), or a Paused VM's owner exited.
  defmodule Drain do
    @moduledoc false
    @enforce_keys [:caller, :path, :hold, :stdin_before]
    # Stdin frames queued before the capture began; they reach the guest before
    # arming. Later frames stay queued until the status returns to :idle.
    defstruct [:caller, :path, :hold, :stdin_before]
  end

  defmodule Arm do
    @moduledoc false
    @enforce_keys [:caller, :id, :hold]
    defstruct [:caller, :id, :hold]
  end

  defmodule Capture do
    @moduledoc false
    @enforce_keys [:caller, :id, :hold]
    # Record only recognized refusals from the guest.
    defstruct [:caller, :id, :hold, :refusal, settled: false, archive_result: nil]
  end

  defmodule Resume do
    @moduledoc false
    @enforce_keys [:caller, :id, :owner]
    defstruct [:caller, :id, :owner]
  end

  defmodule Paused do
    @moduledoc false
    @enforce_keys [:id, :owner]
    defstruct [:id, :owner]
  end

  defmodule Releasing do
    @moduledoc false
    @enforce_keys [:id]
    defstruct [:id]
  end

  defstruct socket: nil,
            ready: false,
            position: {0, 0},
            eligible: true,
            status: :idle,
            stdin: :queue.new(),
            stdin_bytes: 0

  defguard busy(live) when live != nil and live.status != :idle

  defguard ready(live) when live == nil or live.ready

  defguard control_socket(live, socket)
           when is_struct(live, __MODULE__) and live.socket == socket

  defguard holding_stdin(live)
           when is_struct(live, __MODULE__) and (live.status != :idle or live.stdin_bytes > 0)

  defguard releasable_stdin(live)
           when is_struct(live, __MODULE__) and live.stdin_bytes > 0 and
                  (live.status == :idle or
                     (is_struct(live.status, Drain) and
                        live.status.stdin_before > 0))

  # The guest waits as long for its host calls: @drain_timeout in
  # guest/lib/kettlecorn/snapshot.ex.
  @host_call_drain 5_000

  # Must equal GENERATIONS - 1 in rust/src/engine/snapshot.rs.
  @max_generation 4_194_303

  @doc false
  def validate({path, digest, generation})
      when is_binary(digest) and byte_size(digest) == 32 and
             generation in 0..@max_generation//1 do
    with {:ok, path} <- path(path), do: {:ok, {path, digest, generation}}
  end

  def validate(_),
    do:
      {:error,
       "expected {path, 32-byte SHA-256 digest, restore generation from 0 through 4,194,303}"}

  @doc false
  def path(path) when is_binary(path) do
    if path != "" and String.valid?(path) and not String.contains?(path, <<0>>) do
      {:ok, Path.expand(path)}
    else
      {:error, "expected a nonempty checkpoint path"}
    end
  end

  def path(_), do: {:error, "expected a nonempty checkpoint path"}

  def new(path, opts) do
    case opts[:checkpoint] do
      {archive, digest, generation} ->
        {%__MODULE__{},
         [
           "--live-control",
           path,
           "--restore-checkpoint",
           archive,
           "--checkpoint-digest",
           Base.encode16(digest),
           "--checkpoint-generation",
           Integer.to_string(generation)
         ]}

      nil ->
        if opts[:checkpointable], do: {%__MODULE__{}, ["--live-control", path]}, else: {nil, []}
    end
  end

  def connect(live, path) do
    with {:ok, socket} <- Control.connect(path), do: {:ok, %{live | socket: socket}}
  end

  def disconnect(live), do: %{live | socket: nil}

  def close(%{socket: socket}) when socket != nil, do: :gen_tcp.close(socket)
  def close(_live), do: :ok

  def advance(nil, _add_in, _add_out), do: nil

  def advance(%{position: {input, output}} = live, add_in, add_out),
    do: %{live | position: {input + add_in, output + add_out}}

  def held_stdin_usage(live), do: {:queue.len(live.stdin), live.stdin_bytes}

  def hold_stdin(live, frame, size),
    do: %{live | stdin: :queue.in(frame, live.stdin), stdin_bytes: live.stdin_bytes + size}

  def pop_stdin(live) do
    {{:value, frame}, held} = :queue.out(live.stdin)
    size = :erlang.iolist_size(frame)
    live = %{live | stdin: held, stdin_bytes: live.stdin_bytes - size}

    case live.status do
      %Drain{stdin_before: count} ->
        {frame, size, put_in(live.status.stdin_before, count - 1)}

      _ ->
        {frame, size, live}
    end
  end

  def begin(nil, _action, _from, _timeout), do: {:error, :checkpointing_disabled}

  def begin(%{status: op}, _action, _from, _timeout)
      when is_struct(op) and not is_struct(op, Paused),
      do: {:error, :checkpoint_in_progress}

  def begin(%{eligible: false}, {:capture, _, _}, _from, _timeout),
    do: {:error, :checkpoint_unavailable}

  def begin(%{status: :idle} = live, {:capture, path, hold}, from, timeout) do
    caller = caller(from, timeout)
    Process.send_after(self(), {:checkpoint_host_calls, caller.monitor}, @host_call_drain)

    op = %Drain{
      caller: caller,
      path: path,
      hold: hold,
      stdin_before: :queue.len(live.stdin)
    }

    {:ok, {%{live | status: op}, :none}}
  end

  def begin(%{status: %Paused{id: id, owner: owner}} = live, {:resume, id}, from, timeout) do
    op = %Resume{caller: caller(from, timeout), id: id, owner: owner}
    {:ok, send_command(%{live | status: op}, %{type: "resume", id: id})}
  end

  def begin(_live, {:capture, _, _}, _from, _timeout), do: {:error, :checkpoint_in_progress}
  def begin(_live, _action, _from, _timeout), do: {:error, :unknown_checkpoint}

  defp caller({pid, _tag} = from, timeout) do
    monitor = Process.monitor(pid)
    timer = Process.send_after(self(), {:checkpoint_deadline, monitor}, timeout)
    %Caller{from: from, monitor: monitor, timer: timer}
  end

  def progress(%{socket: socket, status: %Drain{stdin_before: 0}} = live, true)
      when socket != nil,
      do: {live, :arm}

  def progress(
        %{
          status: %Capture{settled: false, archive_result: nil},
          position: {input, output}
        } =
          live,
        true
      ),
      do: send_command(live, %{type: "ack", input: input, output: output})

  def progress(live, _idle), do: {live, :none}

  def arm(live, :exhausted), do: {finish(live, {:error, :request_ids_exhausted}), :none}

  def arm(%{status: %Drain{} = op} = live, id) do
    status = %Arm{caller: op.caller, id: id, hold: op.hold}

    send_command(%{live | status: status}, %{
      type: "arm",
      id: id,
      hold: op.hold,
      path: op.path
    })
  end

  defp send_command(live, message) do
    case Control.send(live.socket, message) do
      :ok -> {live, :none}
      {:error, :too_large} -> {finish(live, {:error, :checkpoint_control_too_large}), :none}
      {:error, reason} -> {live, {:failure, {:checkpoint_transport, reason}}}
    end
  end

  def control_reply(live, data) do
    with {:ok, event, id, payload} <- Control.Reply.decode(data),
         :ok <- :inet.setopts(live.socket, active: :once) do
      reply(live, event, id, payload)
    else
      {:error, reason} -> {live, {:failure, reason}}
    end
  end

  defp reply(%{ready: false} = live, :ready, id, nil),
    do: {%{live | ready: true}, {:request_floor, id}}

  defp reply(%{status: %Arm{id: id} = op} = live, :armed, id, nil) do
    op = %Capture{caller: op.caller, id: id, hold: op.hold}
    {%{live | status: op}, {:frame, Protocol.checkpoint_frame(id)}}
  end

  defp reply(
         %{status: %Capture{id: id, archive_result: nil}} = live,
         :saved,
         id,
         digest
       ),
       do: {complete_capture(put_in(live.status.archive_result, {:ok, digest})), :none}

  defp reply(
         %{status: %Capture{id: id, archive_result: nil}} = live,
         :failed,
         id,
         reason
       ),
       do: {complete_capture(put_in(live.status.archive_result, failure(reason))), :none}

  defp reply(%{status: %Arm{id: id}} = live, :failed, id, reason),
    do: {finish(live, failure(reason)), :none}

  defp reply(
         %{status: %Resume{id: id, owner: owner} = op} = live,
         :failed,
         id,
         reason
       ) do
    finish_caller(op.caller, failure(reason))

    status = if owner, do: %Paused{id: id, owner: owner}, else: %Releasing{id: id}

    {%{live | status: status}, :none}
  end

  defp reply(live, _event, _id, _payload), do: {live, :none}

  defp failure(reason), do: {:error, {:checkpoint_failed, reason}}

  defp complete_capture(
         %{status: %Capture{hold: true, id: id, caller: caller, archive_result: {:ok, digest}}} =
           live
       ) do
    reply_caller(caller, {:ok, digest, %LiveCheckpoint{vm: self(), id: id}})
    %{live | status: %Paused{id: id, owner: caller.monitor}}
  end

  defp complete_capture(
         %{status: %Capture{settled: true, refusal: refusal, archive_result: result}} = live
       )
       when result != nil do
    case result do
      {:error, {:checkpoint_failed, :capture_refused}} when refusal != nil ->
        finish(live, failure(refusal))

      result ->
        finish(live, result)
    end
  end

  defp complete_capture(live), do: live

  def finish(%{status: %Resume{owner: ref} = op} = live, result) when is_reference(ref) do
    Process.demonitor(ref, [:flush])
    finish_caller(op.caller, result)
    %{live | status: :idle}
  end

  def finish(%{status: %{caller: %Caller{} = caller}} = live, result) do
    finish_caller(caller, result)
    %{live | status: :idle}
  end

  def finish(live, _result), do: live

  defp finish_caller(caller, result) do
    Process.demonitor(caller.monitor, [:flush])
    reply_caller(caller, result)
  end

  defp reply_caller(caller, result) do
    Process.cancel_timer(caller.timer)
    if result, do: GenServer.reply(caller.from, result)
  end

  def deadline(%{status: %Drain{caller: %Caller{monitor: ref}}} = live, ref, true),
    do: cancel(live, {:error, :requests_unsettled})

  def deadline(%{status: %{caller: %Caller{monitor: ref}}} = live, ref, _calls_pending),
    do: cancel(live, {:error, :timeout})

  def deadline(_live, _ref, _calls_pending), do: :unhandled

  def host_call_deadline(%{status: %Drain{caller: %Caller{monitor: ref}}} = live, ref, false),
    do: cancel(live, failure(:host_calls_pending))

  def host_call_deadline(_live, _ref, _idle), do: :unhandled

  defp cancel(%{status: %{id: id} = op} = live, result)
       when is_struct(op, Arm) or is_struct(op, Capture) or is_struct(op, Resume) do
    live = finish(live, result)
    live = if awaiting_guest?(op), do: %{live | status: %Releasing{id: id}}, else: live
    abort(live, id)
  end

  defp cancel(live, result), do: {finish(live, result), :none}

  defp awaiting_guest?(%Capture{settled: false}), do: true
  defp awaiting_guest?(%Resume{}), do: true
  defp awaiting_guest?(_op), do: false

  defp abort(live, id), do: send_command(live, %{type: "abort", id: id})

  def invalidate(nil), do: {nil, :none}

  def invalidate(live) do
    live = %{live | eligible: false}

    case live.status do
      op when is_struct(op, Drain) or is_struct(op, Arm) or is_struct(op, Capture) ->
        cancel(live, {:error, :checkpoint_unavailable})

      _ ->
        {live, :none}
    end
  end

  def caller_down(%{status: %Paused{id: id, owner: ref}} = live, ref),
    do: abort(%{live | status: %Releasing{id: id}}, id)

  def caller_down(%{status: %Resume{id: id, owner: ref}} = live, ref) when is_reference(ref),
    do: abort(put_in(live.status.owner, nil), id)

  def caller_down(%{status: %{caller: %Caller{monitor: ref}}} = live, ref), do: cancel(live, nil)
  def caller_down(_live, _ref), do: :unhandled

  def guest_reply(%{status: %Capture{id: id, settled: false} = op} = live, id, result) do
    live = %{live | status: %{op | settled: true, refusal: refusal(result)}}

    if live.status.archive_result == nil,
      do: send_command(live, %{type: "settle", id: id}),
      else: {complete_capture(live), :none}
  end

  def guest_reply(%{status: %Resume{id: id}} = live, id, _result),
    do: {finish(live, :ok), :none}

  def guest_reply(%{status: %Releasing{id: id}} = live, id, _result),
    do: {%{live | status: :idle}, :none}

  def guest_reply(%{status: %{id: id} = op} = live, id, _result)
      when is_struct(op, Arm) or is_struct(op, Capture),
      do: {live, :none}

  def guest_reply(_live, _id, _result), do: :unhandled

  # Guest refusals that need a different remedy than other capture failures.
  defp refusal({:ok, {:error, reason}})
       when reason in [:host_calls_pending, :interrupted_host_call],
       do: reason

  defp refusal(_result), do: nil
end
