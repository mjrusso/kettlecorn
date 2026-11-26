defmodule Bot do
  def init(%{"center" => {cx, _}}) do
    for y <- 0..15 do
      board_y = 4 + y

      cells =
        for x <- 0..y, Bitwise.band(x, y) == x do
          {cx + 2 * x - y, board_y}
        end

      {:ok, pid} = GenServer.start_link(Bot.Row, {cells, 2 * y})

      {board_y, pid}
    end
  end

  def frame(%{"tick" => tick, "pulses" => pulses}, workers) do
    arrivals =
      Enum.group_by(pulses, fn {_, {_, y}, _} -> y end, fn {_, cell, _} -> cell end)

    requests =
      for {y, pid} <- workers do
        ref = make_ref()
        send(pid, {:paint, self(), ref, tick, Map.get(arrivals, y, [])})
        ref
      end

    marks =
      Enum.flat_map(requests, fn ref ->
        receive do
          {^ref, marks} -> marks
        end
      end)

    {%{"marks" => marks}, workers}
  end
end

defmodule Bot.Row do
  use GenServer

  @impl true
  def init({cells, reveal_at}), do: {:ok, %{cells: cells, reveal_at: reveal_at, lit_until: %{}}}

  @impl true
  def handle_info({:paint, caller, ref, tick, _arrivals}, row) when tick < row.reveal_at do
    send(caller, {ref, []})
    {:noreply, row}
  end

  def handle_info({:paint, caller, ref, tick, arrivals}, row) do
    {marks, lit_until} =
      Enum.map_reduce(row.cells, row.lit_until, fn cell, lit_until ->
        lit_until =
          if cell in arrivals, do: Map.put(lit_until, cell, tick + 8), else: lit_until

        ink = if Map.get(lit_until, cell, 0) > tick, do: 3, else: 0
        {{cell, ink}, lit_until}
      end)

    send(caller, {ref, marks})
    {:noreply, %{row | lit_until: lit_until}}
  end
end
