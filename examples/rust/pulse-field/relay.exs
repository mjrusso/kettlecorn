defmodule Bot do
  @radii [5, 8, 11, 14]

  def init(%{"center" => {cx, cy}}) do
    actors =
      for {radius, id} <- Enum.with_index(@radii, 1) do
        track = square(cx, cy, radius)
        start = div((id - 1) * tuple_size(track), length(@radii))
        {:ok, pid} = GenServer.start_link(Bot.Actor, {id, track, start})
        {id, pid}
      end

    successors = Enum.drop(actors, 1) ++ Enum.take(actors, 1)

    for {{_, pid}, next} <- Enum.zip(actors, successors) do
      send(pid, {:successor, next})
    end

    actors
  end

  def frame(%{"tick" => tick, "pulses" => pulses}, actors) do
    requests =
      for {_, pid} <- actors do
        ref = make_ref()
        send(pid, {:step, self(), ref, tick})
        ref
      end

    {positions, messages} =
      Enum.reduce(requests, {[], []}, fn ref, {positions, messages} ->
        receive do
          {^ref, position, nil} -> {[position | positions], messages}
          {^ref, position, handoff} -> {[position | positions], [handoff | messages]}
        end
      end)

    mirrors = for {_id, cell, _ink, mirror} <- positions, mirror, into: %{}, do: {cell, mirror}

    turns =
      for {id, cell, {dx, dy}} <- pulses, mirror = mirrors[cell] do
        direction = if mirror == :slash, do: {-dy, -dx}, else: {dy, dx}
        {id, direction}
      end

    {%{"turns" => turns, "actors" => positions, "messages" => messages}, actors}
  end

  defp square(cx, cy, radius) do
    left = cx - radius
    right = cx + radius
    top = cy - radius
    bottom = cy + radius

    (Enum.map(left..(right - 1), &{&1, top}) ++
       Enum.map(top..(bottom - 1), &{right, &1}) ++
       Enum.map(right..(left + 1)//-1, &{&1, bottom}) ++
       Enum.map(bottom..(top + 1)//-1, &{left, &1}))
    |> List.to_tuple()
  end
end

defmodule Bot.Actor do
  use GenServer

  @handoff_delay 16

  @impl true
  def init({id, track, start}) do
    {:ok,
     %{
       id: id,
       track: track,
       index: start,
       direction: 1,
       handoff_at: if(id == 1, do: @handoff_delay),
       next: nil,
       baton: nil
     }}
  end

  @impl true
  def handle_info({:successor, next}, actor), do: {:noreply, %{actor | next: next}}
  def handle_info({:baton, sent_at}, actor), do: {:noreply, %{actor | baton: sent_at}}

  def handle_info({:step, caller, ref, tick}, actor) do
    %{id: id, track: track, next: {next_id, next_pid}} = actor = take_baton(actor, tick)

    index =
      if rem(tick, 2) == 0,
        do: Integer.mod(actor.index + actor.direction, tuple_size(track)),
        else: actor.index

    mirror = if actor.handoff_at, do: if(actor.direction == 1, do: :slash, else: :backslash)
    position = {id, elem(track, index), rem(id - 1, 4), mirror}
    actor = %{actor | index: index}

    if tick == actor.handoff_at do
      send(next_pid, {:baton, tick})
      send(caller, {ref, position, {id, next_id, nil}})
      {:noreply, %{actor | handoff_at: nil}}
    else
      send(caller, {ref, position, nil})
      {:noreply, actor}
    end
  end

  # The baton takes effect at the first step after the tick it was passed in.
  defp take_baton(%{baton: sent_at} = actor, tick) when is_integer(sent_at) and sent_at < tick,
    do: %{actor | baton: nil, direction: -actor.direction, handoff_at: tick + @handoff_delay}

  defp take_baton(actor, _tick), do: actor
end
