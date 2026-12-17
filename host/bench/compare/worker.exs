defmodule Bench.UnkernelWorker do
  @timeout 180_000

  def start(script, args \\ []) do
    node =
      System.find_executable("node") || raise "Node.js is required for the Unkernel benchmark"

    Port.open({:spawn_executable, node}, [
      :binary,
      :exit_status,
      {:line, 1024},
      {:args, [script | args]}
    ])
  end

  def os_pid(port), do: Keyword.fetch!(Port.info(port), :os_pid)

  def send_line(port, line), do: true = Port.command(port, line <> "\n")

  def read_line(port) do
    receive do
      {^port, {:data, {:eol, line}}} -> line
      {^port, {:exit_status, status}} -> raise "Unkernel worker exited with status #{status}"
    after
      @timeout -> raise "timed out waiting for an Unkernel worker reply"
    end
  end

  def await_exit(port) do
    receive do
      {^port, {:exit_status, 0}} -> :ok
      {^port, {:exit_status, status}} -> raise "Unkernel worker exited with status #{status}"
    after
      @timeout -> raise "timed out waiting for the Unkernel worker to exit"
    end
  end
end
