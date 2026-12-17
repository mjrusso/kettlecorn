Code.require_file("../memory_stats.exs", __DIR__)
Code.require_file("worker.exs", __DIR__)

defmodule Bench.Forks do
  alias Bench.{MemoryStats, UnkernelWorker}

  @timeout 180_000
  @bytes 4 * 1024 * 1024
  @expected [0, @bytes]
  @worker Path.join(__DIR__, "unkernel/fork.mjs")

  def run(count, work, runtime) do
    IO.puts("\nForks from a ready Elixir VM (#{div(@bytes, 1024 * 1024)} MiB of guest state)")

    compare(count, kettlecorn(work, runtime))
    compare(count, unkernel(work))
  end

  defp kettlecorn(work, runtime) do
    archive = Path.join(work, "fork.kc")

    options = [
      runtime: runtime,
      checkpointable: true,
      cache_dir: Path.join(work, "fork-cache"),
      stop_with: self()
    ]

    source = File.read!(Path.join(__DIR__, "fork_state.exs"))

    fresh = fn ->
      {:ok, vm} = Kettlecorn.start(options)
      {:ok, _} = Kettlecorn.eval(vm, source, timeout: @timeout)

      {:ok, %{"value" => @expected}} =
        Kettlecorn.eval(vm, "Bench.ForkState.seed()", timeout: @timeout)

      vm
    end

    vm = fresh.()

    digest =
      try do
        capture("Kettlecorn", archive, fn ->
          {:ok, digest} = Kettlecorn.save_checkpoint(vm, archive, @timeout)
          digest
        end)
      after
        Kettlecorn.stop(vm)
      end

    generations = :atomics.new(1, [])

    %{
      name: "Kettlecorn",
      fresh: fresh,
      restore: fn ->
        generation = :atomics.add_get(generations, 1, 1) - 1
        {:ok, vm} = Kettlecorn.start([checkpoint: {archive, digest, generation}] ++ options)
        vm
      end,
      request: fn vm, line ->
        {:ok, %{"value" => result}} =
          Kettlecorn.eval(vm, "Bench.ForkState.request(request)",
            binding: %{request: line},
            timeout: @timeout
          )

        result
      end,
      pids: fn _guests -> MemoryStats.launcher_pids() end,
      stop: &Kettlecorn.stop/1
    }
  end

  defp unkernel(work) do
    snapshot = Path.join(work, "fork.snap")
    fresh = fn -> UnkernelWorker.start(@worker, ["fresh", snapshot]) end

    request = fn port, line ->
      UnkernelWorker.send_line(port, line)
      port |> UnkernelWorker.read_line() |> JSON.decode!()
    end

    port = fresh.()

    try do
      @expected = request.(port, "read")

      capture("Unkernel", snapshot, fn ->
        UnkernelWorker.send_line(port, "capture")
        "saved" = UnkernelWorker.read_line(port)
      end)

      UnkernelWorker.await_exit(port)
    after
      if Port.info(port), do: Port.close(port)
    end

    %{
      name: "Unkernel",
      fresh: fresh,
      restore: fn -> UnkernelWorker.start(@worker, ["restore", snapshot]) end,
      request: request,
      pids: fn ports -> Enum.map(ports, &UnkernelWorker.os_pid/1) end,
      stop: fn port ->
        UnkernelWorker.send_line(port, "stop")
        UnkernelWorker.await_exit(port)
      end
    }
  end

  defp compare(count, driver) do
    batch_sizes = Enum.uniq([1, count])

    for size <- batch_sizes, do: measure(driver, "fresh", size, driver.fresh)
    measure(driver, "first restore", 1, driver.restore)
    for size <- batch_sizes, do: measure(driver, "repeat restore", size, driver.restore)
  end

  defp capture(runtime, path, save) do
    {us, result} = :timer.tc(save)

    :io.format("~s capture to file: ~.2f ms, ~.1f MiB~n", [
      runtime,
      us / 1000,
      File.stat!(path).size / 1_048_576
    ])

    result
  end

  defp measure(driver, label, count, start) do
    started = System.monotonic_time(:microsecond)

    runs =
      for _ <- 1..count do
        guest = start.()
        @expected = driver.request.(guest, "read")
        {guest, System.monotonic_time(:microsecond) - started}
      end

    guests = Enum.map(runs, &elem(&1, 0))

    try do
      pids = driver.pids.(guests)
      ^count = length(pids)
      before_mib = total_pss(pids)

      for {guest, id} <- Enum.with_index(guests, 1) do
        [^id, @bytes] = driver.request.(guest, "write #{id}")
      end

      for {guest, id} <- Enum.with_index(guests, 1) do
        [^id, @bytes] = driver.request.(guest, "read")
      end

      after_mib = total_pss(pids)
      {_, first} = hd(runs)
      {_, last} = List.last(runs)

      :io.format(
        "~s (~B VMs): first reply ~.2f ms, all replies ~.2f ms, total PSS ~.1f -> ~.1f MiB~n",
        ["#{driver.name}, #{label}", count, first / 1000, last / 1000, before_mib, after_mib]
      )
    after
      Enum.each(guests, driver.stop)
    end
  end

  defp total_pss(pids), do: Enum.sum_by(MemoryStats.rollups(pids), & &1.pss) / 1024
end

Bench.Forks.run(
  Bench.MemoryStats.vm_count(),
  System.fetch_env!("KETTLECORN_BENCH_WORK"),
  System.fetch_env!("KETTLECORN_RUNTIME")
)
