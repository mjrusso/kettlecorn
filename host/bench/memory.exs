# Run with `just bench-memory`. BENCH_VMS sets the number of idle VMs.

Code.require_file("memory_stats.exs", __DIR__)

defmodule Bench.Memory do
  alias Bench.MemoryStats

  def kettlecorn(count, runtime) do
    # Fill the component cache before starting the launchers whose memory we sample.
    {:ok, vm} = Kettlecorn.start(runtime: runtime)
    :ok = Kettlecorn.stop(vm)

    vms =
      for _ <- 1..count do
        {:ok, vm} = Kettlecorn.start(runtime: runtime, stop_with: self())
        vm
      end

    try do
      for vm <- vms do
        {:ok, %{"value" => 2}} = Kettlecorn.eval(vm, "1 + 1")
      end

      pids = MemoryStats.launcher_pids()
      ^count = length(pids)
      MemoryStats.report("Kettlecorn (one launcher per guest)", pids)
    after
      Enum.each(vms, &Kettlecorn.stop/1)
    end
  end
end

if not File.exists?("/proc/self/smaps_rollup") do
  IO.puts("/proc/self/smaps_rollup is unavailable; this benchmark requires Linux.")
  System.halt(0)
end

Bench.Memory.kettlecorn(Bench.MemoryStats.vm_count(), System.fetch_env!("KETTLECORN_RUNTIME"))
