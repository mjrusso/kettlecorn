defmodule ForkSearch.CLI do
  @moduledoc "Runs fork searches and replays. See the fork-search README for commands and options."

  alias ForkSearch.{Bank, Checkpoint, Cluster, Failure, Generations, Guest, Search, Shrink}

  @switches [
    mode: :string,
    seconds: :integer,
    workers: :integer,
    corpus: :boolean,
    steps: :integer,
    out: :string,
    seed: :integer,
    help: :boolean
  ]

  @usage """
  Usage: just fork-search bank|cluster [options]
         just fork-search repro FAILURE_DIR

  Options: --mode bug|fixed, --seconds N, --workers N, --steps N, --no-corpus,
  --seed N, --out OUT_DIR. See examples/fork_search/README.md.
  """

  def main(argv) do
    case parse(argv) do
      {:ok, :bank, opts} ->
        opts = run_directory(opts)
        search(Bank, bank_config(opts) |> compiled(:bank, opts), opts)

      {:ok, :cluster, opts} ->
        opts = run_directory(opts)
        search(Cluster, cluster_config(opts) |> compiled(:replicated_bank, opts), opts)

      {:ok, {:repro, dir}, _opts} ->
        repro(expand(dir))

      :help ->
        IO.write(@usage)

      {:error, message} ->
        IO.puts(:stderr, "fork-search: #{message}")
        IO.write(:stderr, @usage)
        System.halt(2)
    end
  end

  @doc """
  Parses command-line arguments into a command and options, or `:help` for
  `--help`. Rejects unknown commands and options, missing arguments, modes
  other than `bug` and `fixed`, and counts below 1.
  """
  def parse(argv) do
    with {opts, args, []} <- OptionParser.parse(argv, strict: @switches, aliases: [h: :help]),
         false <- Keyword.get(opts, :help, false),
         :ok <- check_mode(opts[:mode]),
         :ok <- check_positive(opts, [:seconds, :workers, :steps]) do
      case args do
        ["bank"] -> {:ok, :bank, opts}
        ["cluster"] -> {:ok, :cluster, opts}
        ["repro", dir] -> {:ok, {:repro, dir}, opts}
        _ -> {:error, "expected bank, cluster, or repro FAILURE_DIR"}
      end
    else
      true ->
        :help

      {_opts, _args, [{option, nil} | _]} ->
        {:error, "unknown option #{option}"}

      {_opts, _args, [{option, value} | _]} ->
        {:error, "invalid value #{inspect(value)} for #{option}"}

      {:error, _message} = error ->
        error
    end
  end

  defp check_mode(mode) when mode in [nil, "bug", "fixed"], do: :ok
  defp check_mode(mode), do: {:error, "--mode must be bug or fixed, not #{inspect(mode)}"}

  defp check_positive(opts, keys) do
    case Enum.find(keys, &(Keyword.get(opts, &1, 1) < 1)) do
      nil -> :ok
      key -> {:error, "--#{key} must be at least 1"}
    end
  end

  # `just fork-search` runs in host/; resolve paths from where it was invoked.
  defp expand(path), do: Path.expand(path, System.get_env("FORK_SEARCH_DIR", File.cwd!()))

  defp run_directory(opts) do
    parent = if opts[:out], do: expand(opts[:out]), else: System.tmp_dir!()
    File.mkdir_p!(parent)
    {dir, 0} = System.cmd("mktemp", ["-d", Path.join(parent, "fork-search-XXXXXXXX")])
    Keyword.put(opts, :out, String.trim_trailing(dir, "\n"))
  end

  defp bank_config(opts) do
    mode = if opts[:mode] == "fixed", do: "call", else: "cast"
    accounts = 1000

    %{
      runtime: runtime(),
      mode: mode,
      accounts: accounts,
      balance: 100,
      description: "#{accounts} account processes, credits sent with #{mode}"
    }
  end

  defp cluster_config(opts) do
    fixed = opts[:mode] == "fixed"
    ack = if fixed, do: "after every backup applied a transfer", else: "before replicating"

    %{
      runtime: runtime(),
      fixed: fixed,
      accounts: 10,
      description: "3 nodes, acknowledging #{ack}"
    }
  end

  defp search(system, config, opts) do
    header(system, config)
    {:ok, pool} = Generations.start_link()

    result =
      Search.run(
        system,
        config,
        [
          dir: Path.join(opts[:out], "checkpoints"),
          pool: pool
        ] ++ Keyword.take(opts, [:seconds, :workers, :steps, :seed, :corpus])
      )

    summarize(system, config, pool, result, opts)
  end

  defp header(system, config) do
    IO.puts("""

    #{inspect(system)}: #{config.description}
    """)
  end

  defp summarize(system, config, pool, result, opts) do
    %{stats: stats} = result

    IO.puts("""

    #{stats.forks} forks in #{stats.seconds} s (#{Float.round(stats.forks / max(stats.seconds, 0.1), 1)}/s), \
    #{stats.signatures} signatures seen#{if stats.crashes > 0, do: ", #{stats.crashes} forks crashed", else: ""}
    """)

    case result do
      %{status: :failed, failure: failure} -> explain(system, config, pool, failure, opts)
      %{status: :crashed} -> IO.puts("Stopped: every fork in a round crashed.")
      %{status: status} -> IO.puts("No invariant violated (#{status}).")
    end
  end

  defp explain(system, config, pool, failure, opts) do
    IO.puts("Invariant violated in a fork of a depth-#{failure.depth} checkpoint:")
    Enum.each(failure.violations, &IO.puts("  #{&1}"))

    if failure.path != [] do
      IO.puts("\nCommands that led to the checkpoint:")

      for {id, commands} <- failure.path do
        IO.puts("  checkpoint ##{id}:")
        Enum.each(commands, &IO.puts("    #{system.describe(&1)}"))
      end
    end

    IO.puts("\nCommands the fork ran:")
    Enum.each(failure.commands, &IO.puts("  #{system.describe(&1)}"))

    IO.puts("\nTrying a shorter reproduction...")
    shrunk = Shrink.run(system, config, pool, failure)
    {failed, runs} = shrunk.reproduced

    IO.puts("\nReplay commands (violation in #{failed}/#{runs} runs):")
    Enum.each(shrunk.commands, &IO.puts("  #{system.describe(&1)}"))
    IO.puts("\nState before the invariant check:")
    IO.puts(format_state(shrunk.state))
    IO.puts("\nViolations on the final replay:")
    Enum.each(shrunk.violations, &IO.puts("  #{&1}"))

    dir =
      Failure.save(
        Path.join(opts[:out], "failure"),
        system,
        failure.checkpoint,
        shrunk.commands,
        pool
      )

    :ok = Checkpoint.discard(failure.checkpoint)

    IO.puts("""

    Saved the starting checkpoint and replay commands to #{dir}
    To replay, run just fork-search repro '#{String.replace(dir, ["'", "\\"], fn character -> "'\\#{character}'" end)}'
    """)
  end

  defp repro(dir) do
    %{system: system, checkpoint: checkpoint, commands: commands, next_generation: next} =
      Failure.load(dir)

    config = %{runtime: runtime()}
    {:ok, pool} = Generations.start_replay(dir, next)

    IO.puts("Restoring the saved checkpoint from #{dir} and running:")
    Enum.each(commands, &IO.puts("  #{system.describe(&1)}"))

    {us, violations} =
      :timer.tc(fn -> Shrink.replay(system, config, pool, checkpoint, commands) end)

    IO.puts(
      "\n#{if violations == [], do: "No violation this time", else: "Violated"} (#{div(us, 1000)} ms):"
    )

    Enum.each(violations, &IO.puts("  #{&1}"))
  end

  defp format_state(state) when is_map(state) do
    Enum.map_join(state, "\n", fn {key, value} -> "  #{key}: #{format_value(value)}" end)
  end

  defp format_state(state), do: "  #{inspect(state)}"

  defp format_value(value) when is_map(value),
    do: Enum.map_join(value, ", ", fn {k, v} -> "#{k} #{v}" end)

  defp format_value(value) when is_binary(value), do: value
  defp format_value(value), do: inspect(value)

  defp runtime, do: System.fetch_env!("KETTLECORN_RUNTIME")

  defp compiled(config, app, opts) do
    {us, dir} =
      :timer.tc(fn -> Guest.compile(app, config.runtime, Path.join(opts[:out], "guest")) end)

    IO.puts("Compiled guest/#{app} in a guest VM in #{Float.round(us / 1_000_000, 1)} s")
    Map.put(config, :app, dir)
  end
end
