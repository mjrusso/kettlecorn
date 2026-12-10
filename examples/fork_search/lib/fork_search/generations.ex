defmodule ForkSearch.Generations do
  @moduledoc """
  Hands out restore generations from one range.

  Every restore in a checkpoint lineage needs its own generation, so
  references and unique integers created after the restore do not collide.
  """
  use Agent

  @max 4_194_303

  def start_link, do: Agent.start_link(fn -> %{next: 0, claims: nil} end)

  def start_replay(dir, first) when first in 0..(@max + 1)//1 do
    claims = Path.join(dir, "replay-generations")
    File.mkdir_p!(claims)

    next =
      for name <- File.ls!(claims),
          {generation, ""} <- [Integer.parse(name)],
          generation >= first and generation <= @max,
          reduce: first do
        next -> max(next, generation + 1)
      end

    Agent.start_link(fn -> %{next: next, claims: claims} end)
  end

  def watermark(pool), do: Agent.get(pool, & &1.next)

  def next(pool) do
    case Agent.get_and_update(pool, &allocate/1) do
      {:ok, generation} -> generation
      {:error, :exhausted} -> raise "restore generations exhausted"
      {:error, %File.Error{} = error} -> raise error
    end
  end

  defp allocate(%{next: next, claims: nil} = state) when next <= @max,
    do: {{:ok, next}, %{state | next: next + 1}}

  defp allocate(%{next: next, claims: claims} = state) when next <= @max do
    path = Path.join(claims, Integer.to_string(next))

    # Exclusive creation reserves a generation across replay processes.
    case File.open(path, [:write, :exclusive], fn _ -> :ok end) do
      {:ok, :ok} ->
        {{:ok, next}, %{state | next: next + 1}}

      {:error, :eexist} ->
        allocate(%{state | next: next + 1})

      {:error, reason} ->
        error = %File.Error{reason: reason, action: "reserve restore generation", path: path}
        {{:error, error}, state}
    end
  end

  defp allocate(exhausted), do: {{:error, :exhausted}, exhausted}
end
