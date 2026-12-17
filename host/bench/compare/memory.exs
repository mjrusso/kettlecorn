Code.require_file("../memory_stats.exs", __DIR__)
Code.require_file("worker.exs", __DIR__)

alias Bench.{MemoryStats, UnkernelWorker}

script = Path.join(__DIR__, "unkernel/idle.mjs")

ports =
  for _ <- 1..MemoryStats.vm_count() do
    port = UnkernelWorker.start(script)
    "ready" = UnkernelWorker.read_line(port)
    port
  end

try do
  MemoryStats.report(
    "Unkernel (one Node process per guest)",
    Enum.map(ports, &UnkernelWorker.os_pid/1)
  )
after
  for port <- ports, Port.info(port), do: Port.close(port)
end
