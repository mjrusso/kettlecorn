defmodule Kettlecorn.Snapshot do
  @moduledoc false
  use GenServer

  @compile {:no_warn_undefined, :wasm}
  @drain_timeout 5_000

  def install do
    {:ok, _pid} = GenServer.start(__MODULE__, nil, name: :kettlecorn_snapshot)
    :ok
  end

  def begin_call(pid), do: GenServer.call(pid, :begin_call, :infinity)

  def finish_call({pid, ref}, result) do
    GenServer.cast(pid, {:finish, ref, result in [{:error, :timeout}, {:error, :interrupted}]})
  end

  @impl true
  def init(nil) do
    {:ok, %{active: MapSet.new(), interrupted: false, checkpoint: nil}}
  end

  @impl true
  def handle_call(:begin_call, {caller, _}, %{checkpoint: nil} = state) do
    ref = Process.monitor(caller)
    {:reply, {:ok, {self(), ref}}, %{state | active: MapSet.put(state.active, ref)}}
  end

  def handle_call(:begin_call, _, state), do: {:reply, {:error, :checkpoint_preparing}, state}

  def handle_call({"checkpoint", attempt}, from, %{checkpoint: nil} = state)
      when is_integer(attempt) and attempt in 1..4_294_967_295 do
    timer = :erlang.start_timer(@drain_timeout, self(), :drain)
    {:noreply, finish_drain(%{state | checkpoint: {:draining, from, timer, attempt}})}
  end

  def handle_call({"checkpoint", _}, _, state), do: {:reply, {:error, :checkpoint_busy}, state}

  @impl true
  def handle_cast({:finish, ref, interrupted?}, state) do
    Process.demonitor(ref, [:flush])
    {:noreply, settle(state, ref, interrupted?)}
  end

  @impl true
  def handle_info(:poll_checkpoint, %{checkpoint: {:parking, from}} = state) do
    case :wasm.snapshot_status() do
      :pending ->
        Process.send_after(self(), :poll_checkpoint, 5)
        {:noreply, state}

      :refused ->
        {:noreply, reply_checkpoint(state, from, {:error, :capture_refused})}

      :restored ->
        reply_checkpoint(state, from, :restored)
        Kettlecorn.Event.send(%{event: :boot_ready, embedded_api: 1})
        {:stop, :normal, state}

      :restored_checkpointable ->
        state = reply_checkpoint(state, from, :restored_checkpointable)
        Kettlecorn.Event.send(%{event: :boot_ready, embedded_api: 1})
        {:noreply, state}

      status ->
        {:noreply, reply_checkpoint(state, from, status)}
    end
  end

  def handle_info({:DOWN, ref, :process, _, _}, state), do: {:noreply, settle(state, ref, true)}

  def handle_info({:timeout, timer, :drain}, %{checkpoint: {:draining, from, timer, _}} = state),
    do: {:noreply, reply_checkpoint(state, from, {:error, :host_calls_pending})}

  def handle_info({:timeout, _, :drain}, state), do: {:noreply, state}

  defp reply_checkpoint(state, from, result) do
    GenServer.reply(from, result)
    %{state | checkpoint: nil}
  end

  defp settle(state, ref, interrupted?) do
    if MapSet.member?(state.active, ref) do
      finish_drain(%{
        state
        | active: MapSet.delete(state.active, ref),
          interrupted: state.interrupted or interrupted?
      })
    else
      state
    end
  end

  defp finish_drain(%{checkpoint: {:draining, from, timer, attempt}} = state) do
    if MapSet.size(state.active) == 0 do
      Process.cancel_timer(timer)

      start_parking(state, from, attempt)
    else
      state
    end
  end

  defp finish_drain(state), do: state

  # An abandoned host call may still be running on the host and reply after the capture.
  defp start_parking(%{interrupted: true} = state, from, _attempt),
    do: reply_checkpoint(%{state | interrupted: false}, from, {:error, :interrupted_host_call})

  defp start_parking(state, from, attempt) do
    case :wasm.snapshot_request(attempt) do
      :ok ->
        send(self(), :poll_checkpoint)
        %{state | checkpoint: {:parking, from}}

      error ->
        reply_checkpoint(state, from, error)
    end
  end
end
