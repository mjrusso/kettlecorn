defmodule ForkSearch.Shrink do
  @moduledoc "Tries shorter command sequences from the same checkpoint."

  def run(system, config, pool, failure, opts \\ []) do
    log = Keyword.get(opts, :log, &IO.puts/1)
    runs = Keyword.get(opts, :runs, 10)
    replay = &replay(system, config, pool, failure.checkpoint, &1)

    commands = drop_each(failure.commands, 0, replay)
    log.("  commands: #{length(failure.commands)} -> #{length(commands)}")

    focus = system.focus(commands)

    commands =
      cond do
        focus == [] ->
          commands

        replay.(focus ++ commands) != [] ->
          log.("  still fails after #{Enum.map_join(focus, ", ", &system.describe/1)}")
          focus ++ commands

        true ->
          log.("  replay with reduced state did not fail")
          commands
      end

    failures =
      1..runs
      |> Task.async_stream(fn _ -> replay.(commands) end, max_concurrency: 6, timeout: 120_000)
      |> Enum.count(fn {:ok, violations} -> violations != [] end)

    {state, violations} =
      in_fork(system, config, pool, failure.checkpoint, commands, fn instance ->
        {system.inspect_state(instance, commands), system.check(instance)}
      end)

    %{commands: commands, reproduced: {failures, runs}, state: state, violations: violations}
  end

  @doc "Restores `checkpoint`, runs `commands`, and returns the violated invariants."
  def replay(system, config, pool, checkpoint, commands),
    do: in_fork(system, config, pool, checkpoint, commands, &system.check/1)

  defp in_fork(system, config, pool, checkpoint, commands, fun) do
    instance = system.restore(config, checkpoint, pool)

    try do
      Enum.each(commands, &system.run(instance, &1))
      fun.(instance)
    after
      system.stop(instance)
    end
  end

  defp drop_each(commands, index, _replay) when index >= length(commands), do: commands

  defp drop_each(commands, index, replay) do
    candidate = List.delete_at(commands, index)

    if candidate != [] and replay.(candidate) != [] do
      drop_each(candidate, index, replay)
    else
      drop_each(commands, index + 1, replay)
    end
  end
end
