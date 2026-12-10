defmodule Kettlecorn.VM.Requests do
  @moduledoc false

  @max_id 0xFFFF_FFFF
  defstruct limit: 1_024, next_id: 1, ids: :wrapping, entries: %{}, monitors: %{}

  def new(limit), do: %__MODULE__{limit: limit}

  # Checkpointable VMs never reuse request IDs; a restored copy continues after
  # the last request ID stored in its checkpoint, which the launcher reports
  # when ready (see after_checkpoint/2). A call whose
  # caller timed out or exited stays as :unsettled_call because the guest may
  # still reply, and a capture must wait for that reply.
  def checkpointable(limit), do: %__MODULE__{limit: limit, ids: :monotonic}

  def idle?(requests), do: requests.entries == %{}

  def calls_pending?(requests) do
    Enum.any?(requests.entries, fn
      {_, {:call, _, _, _}} -> true
      {_, :unsettled_call} -> true
      _ -> false
    end)
  end

  # Guest tokens correlate host replies independently of the frame request ID.
  def host_reply_id, do: 0

  def after_checkpoint(requests, id), do: %{requests | next_id: id + 1}

  def admit(requests, kind, {caller, _tag} = from, timeout) do
    with true <- map_size(requests.entries) < requests.limit,
         {id, requests} <- next_id(requests) do
      monitor = Process.monitor(caller)

      timer =
        if timeout != :infinity,
          do: Process.send_after(self(), {:deadline, id, monitor}, timeout)

      {:ok, id,
       %{
         requests
         | entries: Map.put(requests.entries, id, {kind, from, monitor, timer}),
           monitors: Map.put(requests.monitors, monitor, id)
       }}
    else
      false -> :full
      :exhausted -> :exhausted
    end
  end

  def next_id(%{ids: :monotonic, next_id: id}) when id > @max_id, do: :exhausted

  def next_id(requests) do
    id = requests.next_id
    next = if requests.ids == :wrapping and id == @max_id, do: 1, else: id + 1
    requests = %{requests | next_id: next}

    if Map.has_key?(requests.entries, id),
      do: next_id(requests),
      else: {id, requests}
  end

  def kind(requests, id) do
    case Map.get(requests.entries, id) do
      {kind, _from, _monitor, _timer} -> kind
      :unsettled_call -> :call
      nil -> nil
    end
  end

  def reply(requests, id, result) do
    case Map.get(requests.entries, id) do
      {_kind, from, monitor, timer} ->
        requests = unmonitor(requests, monitor, timer)
        GenServer.reply(from, result)
        %{requests | entries: Map.delete(requests.entries, id)}

      :unsettled_call ->
        %{requests | entries: Map.delete(requests.entries, id)}

      nil ->
        requests
    end
  end

  def expire(requests, id, monitor) do
    if Map.get(requests.monitors, monitor) == id,
      do: timeout(requests, id),
      else: requests
  end

  def timeout(requests, id), do: release_caller(requests, id, {:error, :timeout})

  def caller_down(requests, monitor) do
    case Map.fetch(requests.monitors, monitor) do
      {:ok, id} -> release_caller(requests, id, nil)
      :error -> requests
    end
  end

  def fail_all(requests, reason) do
    Enum.reduce(Map.keys(requests.entries), requests, &reply(&2, &1, {:error, reason}))
  end

  defp release_caller(requests, id, result) do
    case Map.get(requests.entries, id) do
      {kind, from, monitor, timer} ->
        requests = unmonitor(requests, monitor, timer)

        entries =
          if requests.ids == :monotonic and kind == :call do
            Map.put(requests.entries, id, :unsettled_call)
          else
            Map.delete(requests.entries, id)
          end

        if result, do: GenServer.reply(from, result)
        %{requests | entries: entries}

      _ ->
        requests
    end
  end

  defp unmonitor(requests, monitor, timer) do
    if timer, do: Process.cancel_timer(timer)
    Process.demonitor(monitor, [:flush])
    %{requests | monitors: Map.delete(requests.monitors, monitor)}
  end
end
