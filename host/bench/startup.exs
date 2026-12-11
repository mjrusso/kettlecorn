# Run with `just bench-startup`; BENCH_TIME sets seconds per scenario.
# VM starts include copying the guest root and booting OTP. Cold starts
# disable the launcher's component cache. See host/guides/performance.md.

Code.require_file("checkpoint_bench.exs", __DIR__)

time = String.to_integer(System.get_env("BENCH_TIME", "10"))
runtime = System.fetch_env!("KETTLECORN_RUNTIME")

start_stop = fn opts ->
  {:ok, vm} = Kettlecorn.start(Keyword.put(opts, :runtime, runtime))
  :ok = Kettlecorn.stop(vm)
end

run_cli = fn args ->
  {_, 0} =
    System.cmd(Path.expand("../../bin/kettlecorn-run", __DIR__), args,
      env: [{"KETTLECORN_RUNTIME", runtime}],
      stderr_to_stdout: true
    )
end

# Populate the component cache before measuring cached starts.
start_stop.([])

Benchee.run(
  %{
    "VM start + stop, cold (component cache disabled)" => fn ->
      start_stop.(compile_cache: false)
    end,
    "VM start + stop, warm" => fn -> start_stop.([]) end,
    "VM start + stop, warm, preload: true" => fn -> start_stop.(preload: true) end,
    "Kettlecorn.run/2: start, eval \"1 + 1\", stop" => fn ->
      {:ok, %{"value" => 2}} = Kettlecorn.run("1 + 1", runtime: runtime)
    end,
    "4 VMs started concurrently, warm" => fn ->
      1..4
      |> Task.async_stream(fn _ -> start_stop.([]) end, max_concurrency: 4, timeout: 60_000)
      |> Stream.run()
    end,
    "kettlecorn-run -e (CLI), warm" => fn -> run_cli.(["-e", "1 + 1"]) end,
    "native: elixir -e, no sandbox" => fn -> {_, 0} = System.cmd("elixir", ["-e", "1 + 1"]) end
  },
  warmup: 0,
  time: time,
  memory_time: 0,
  print: [fast_warning: false]
)

:ok =
  Kettlecorn.Dir.with_temp(fn dir ->
    warm_cache = Path.join(dir, "warm")
    archive = Path.join(dir, "startup.kc")

    options = [runtime: runtime, max_memory: 128 * 1024 * 1024, stop_with: self()]
    boot_options = [checkpointable: true, cache_dir: warm_cache] ++ options
    {:ok, source} = Kettlecorn.start(boot_options)

    digest =
      try do
        :ok = CheckpointBench.seed!(source)
        {:ok, digest} = Kettlecorn.save_checkpoint(source, archive)
        digest
      after
        Kettlecorn.stop(source)
      end

    generations = :atomics.new(1, [])
    next_generation = fn -> :atomics.add_get(generations, 1, 1) - 1 end

    restore = fn {cache, generation} ->
      {:ok, vm} =
        Kettlecorn.start([checkpoint: {archive, digest, generation}, cache_dir: cache] ++ options)

      {vm, cache}
    end

    check_and_stop = fn {vm, _cache} ->
      try do
        CheckpointBench.verify!(vm)
      after
        Kettlecorn.stop(vm)
      end
    end

    check_and_stop.(restore.({warm_cache, next_generation.()}))
    IO.puts("Startup checkpoint archive: #{File.stat!(archive).size} bytes")

    CheckpointBench.run(
      %{
        "Boot a checkpointable VM" =>
          {fn ->
             {:ok, vm} = Kettlecorn.start(boot_options)
             vm
           end, after_each: &Kettlecorn.stop/1},
        "Restore a checkpoint, image cache miss" =>
          {restore,
           before_each: fn _ ->
             generation = next_generation.()
             {Path.join(dir, "cold-#{generation}"), generation}
           end,
           after_each: fn result ->
             {_vm, cache} = result
             check_and_stop.(result)
             File.rm_rf!(cache)
           end},
        "Restore a checkpoint, cached image" =>
          {restore,
           before_each: fn _ -> {warm_cache, next_generation.()} end, after_each: check_and_stop}
      },
      time
    )

    :ok
  end)
