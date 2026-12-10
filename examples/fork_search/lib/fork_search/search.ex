defmodule ForkSearch.Search do
  @moduledoc """
  Searches saved VM states for invariant violations. See the fork-search README
  for checkpoint selection and replay.

  Options:

    * `:dir` - where checkpoints are written (required)
    * `:pool` - a `ForkSearch.Generations` pool (required)
    * `:seconds` - time budget (default 180)
    * `:workers` - concurrent forks (default 6)
    * `:steps` - commands per fork (default 3)
    * `:fork_timeout` - milliseconds before a fork counts as crashed (default 600,000)
    * `:max_checkpoints` - corpus size (default set by the system)
    * `:corpus` - save new checkpoints (default true); false always forks the root
    * `:seed` - seeds command choices (default 1)
    * `:log` - progress function (default `IO.puts/1`)
  """

  alias ForkSearch.Checkpoint

  @forks_per_round 12

  defmodule Entry do
    @moduledoc false
    defstruct [:id, :checkpoint, depth: 0, tries: 0]
  end

  def run(system, config, opts) do
    limits = system.search_limits()
    opts = Map.merge(defaults(limits.max_checkpoints), Map.new(opts))
    File.mkdir_p!(opts.dir)
    {:ok, tasks} = Task.Supervisor.start_link()
    started = System.monotonic_time(:millisecond)

    root =
      timed(opts, "booted and captured the starting checkpoint", fn ->
        capture_root(system, config, opts.dir)
      end)

    root = %Entry{id: 0, checkpoint: root}

    state = %{
      system: system,
      config: config,
      opts: opts,
      tasks: tasks,
      corpus: %{0 => root},
      lineage: %{0 => {nil, []}},
      signatures: MapSet.new([:root]),
      next_id: 1,
      # The starting checkpoint's transfers use IDs below 10,000.
      ids_per_fork: max(10_000, limits.ids_per_command * opts.steps),
      forks: 0,
      crashes: 0,
      started: started,
      deadline: started + opts.seconds * 1000,
      reported: started
    }

    loop(state)
  end

  defp capture_root(system, config, dir) do
    instance = system.boot(config)

    try do
      system.capture(instance, dir)
    after
      system.stop(instance)
    end
  end

  defp defaults(max_checkpoints) do
    %{
      seconds: 180,
      workers: 6,
      steps: 3,
      fork_timeout: 600_000,
      max_checkpoints: max_checkpoints,
      corpus: true,
      seed: 1,
      log: &IO.puts/1
    }
  end

  defp loop(state) do
    if System.monotonic_time(:millisecond) > state.deadline do
      finish(state, :passed, nil)
    else
      state |> search_round() |> continue()
    end
  end

  defp continue({:failed, state, failure}), do: finish(state, :failed, failure)
  defp continue({:crashed, state}), do: finish(state, :crashed, nil)
  defp continue({:ok, state}), do: state |> report() |> loop()

  defp search_round(state) do
    entry = choose(state)
    count = @forks_per_round
    numbers = (state.forks + 1)..(state.forks + count)
    results = forks(state, entry, numbers)
    state = update_in(state.corpus[entry.id].tries, &(&1 + count))
    absorb(state, entry, results)
  end

  defp forks(state, entry, numbers) do
    known = state.signatures

    Task.Supervisor.async_stream_nolink(
      state.tasks,
      numbers,
      fn number -> fork(state, entry, number, known) end,
      max_concurrency: state.opts.workers,
      timeout: state.opts.fork_timeout,
      on_timeout: :kill_task,
      ordered: false
    )
    |> Enum.map(fn
      {:ok, result} -> result
      {:exit, reason} -> {:crash, reason}
    end)
  end

  defp fork(state, entry, number, known) do
    %{system: system, config: config, opts: opts} = state
    instance = system.restore(config, entry.checkpoint, opts.pool)

    try do
      ctx = %{next_id: number * state.ids_per_fork}
      rng = :rand.seed_s(:exsss, opts.seed * 1_000_000 + number)

      {commands, _rng, _ctx} =
        Enum.reduce(1..opts.steps, {[], rng, ctx}, fn _, {commands, rng, ctx} ->
          {command, rng, ctx} = system.next_command(system.observe(instance), rng, ctx)
          :ok = system.run(instance, command)
          {[command | commands], rng, ctx}
        end)

      signature = system.signature(system.observe(instance))
      new? = opts.corpus and not MapSet.member?(known, signature)
      # Capture before check/1 lets pending work finish.
      checkpoint = if new?, do: system.capture(instance, opts.dir)

      violations =
        try do
          system.check(instance)
        catch
          kind, reason ->
            if checkpoint, do: Checkpoint.discard(checkpoint)
            :erlang.raise(kind, reason, __STACKTRACE__)
        end

      %{
        commands: Enum.reverse(commands),
        signature: signature,
        checkpoint: checkpoint,
        violations: violations
      }
    after
      system.stop(instance)
    end
  end

  defp absorb(state, entry, results) do
    {crashes, results} = Enum.split_with(results, &match?({:crash, _}, &1))

    state = %{
      state
      | forks: state.forks + length(results) + length(crashes),
        crashes: state.crashes + length(crashes)
    }

    for {:crash, reason} <- Enum.take(crashes, 1),
        do: state.opts.log.("  a fork crashed: #{inspect(reason, limit: 8)}")

    case Enum.find(results, &(&1.violations != [])) do
      nil when results == [] ->
        {:crashed, state}

      nil ->
        {:ok, Enum.reduce(results, state, &add(&2, entry, &1))}

      failing ->
        for %{checkpoint: checkpoint} when checkpoint != nil <- results,
            do: Checkpoint.discard(checkpoint)

        {:failed, state,
         %{
           checkpoint: entry.checkpoint,
           depth: entry.depth,
           path: path(state.lineage, entry.id),
           commands: failing.commands,
           violations: failing.violations
         }}
    end
  end

  defp add(state, _parent, %{checkpoint: nil}), do: state

  defp add(state, parent, %{checkpoint: checkpoint, signature: signature, commands: commands}) do
    if MapSet.member?(state.signatures, signature) do
      Checkpoint.discard(checkpoint)
      state
    else
      entry = %Entry{id: state.next_id, checkpoint: checkpoint, depth: parent.depth + 1}

      state.opts.log.(
        "  new checkpoint ##{entry.id} (depth #{entry.depth}) from ##{parent.id}: #{inspect(signature)}"
      )

      %{
        state
        | corpus: Map.put(state.corpus, entry.id, entry),
          lineage: Map.put(state.lineage, entry.id, {parent.id, commands}),
          signatures: MapSet.put(state.signatures, signature),
          next_id: state.next_id + 1
      }
      |> evict()
    end
  end

  defp evict(state) do
    if map_size(state.corpus) > state.opts.max_checkpoints do
      victim =
        state.corpus
        |> Map.values()
        |> Enum.reject(&(&1.id == 0))
        |> Enum.max_by(&{&1.tries, -&1.id})

      Checkpoint.discard(victim.checkpoint)
      # Descendants still need the evicted checkpoint's command history.
      %{state | corpus: Map.delete(state.corpus, victim.id)}
    else
      state
    end
  end

  defp choose(%{opts: %{corpus: false}} = state), do: state.corpus[0]

  defp choose(state) do
    state.corpus |> Map.values() |> Enum.min_by(&{&1.tries, -&1.depth, -&1.id})
  end

  defp report(state) do
    now = System.monotonic_time(:millisecond)

    if now - state.reported >= 5_000 do
      elapsed = (now - state.started) / 1000

      state.opts.log.(
        "  #{round(elapsed)} s: #{state.forks} forks (#{Float.round(state.forks / elapsed, 1)}/s), " <>
          "#{map_size(state.corpus)} checkpoints, #{MapSet.size(state.signatures)} signatures seen"
      )

      %{state | reported: now}
    else
      state
    end
  end

  defp finish(state, status, failure) do
    for {_, entry} <- state.corpus, failure == nil or entry.checkpoint != failure.checkpoint do
      Checkpoint.discard(entry.checkpoint)
    end

    %{
      status: status,
      failure: failure,
      stats: %{
        forks: state.forks,
        crashes: state.crashes,
        checkpoints: map_size(state.corpus),
        signatures: MapSet.size(state.signatures),
        seconds: Float.round((System.monotonic_time(:millisecond) - state.started) / 1000, 1)
      }
    }
  end

  defp path(_lineage, 0), do: []

  defp path(lineage, id) do
    {parent, commands} = lineage[id]
    path(lineage, parent) ++ [{id, commands}]
  end

  defp timed(opts, label, fun) do
    {us, value} = :timer.tc(fun)
    opts.log.("  #{label} in #{Float.round(us / 1_000_000, 2)} s")
    value
  end
end
