defmodule Kettlecorn.BudgetTest do
  use ExUnit.Case, async: true

  @moduletag :tmp_dir

  # CLI scripts start without the evaluator's budget.
  describe "guest budgets" do
    @describetag :integration

    test "stop a worker that exceeds its limit", %{tmp_dir: dir} do
      code = ~S"""

      {worker, monitor} =
        spawn_monitor(fn ->
          :ok = Budget.attach(budget)
          Stream.repeatedly(fn -> :x end) |> Stream.run()
        end)

      receive do
        {:DOWN, ^monitor, :process, ^worker, :killed} -> :ok
      end

      {used, true} = Budget.close(budget)
      true = used > limit
      """

      {output, status} = run_budget(code, dir)
      assert status == 0, output
    end

    test "stop both processes when a descendant exceeds the limit", %{tmp_dir: dir} do
      code = ~S"""
      parent = self()

      {worker, worker_monitor} =
        spawn_monitor(fn ->
          :ok = Budget.attach(budget)

          child =
            spawn(fn ->
              receive do
                :go -> Stream.repeatedly(fn -> :x end) |> Stream.run()
              end
            end)

          send(parent, {:child, child})
          Process.sleep(:infinity)
        end)

      child = receive do: ({:child, pid} -> pid)
      child_monitor = Process.monitor(child)
      send(child, :go)

      receive do
        {:DOWN, ^worker_monitor, :process, ^worker, :killed} -> :ok
      end

      receive do
        {:DOWN, ^child_monitor, :process, ^child, :killed} -> :ok
      end

      {used, true} = Budget.close(budget)
      true = used > limit
      """

      {output, status} = run_budget(code, dir)
      assert status == 0, output
    end

    test "exclude existing servers and reject reattachment", %{tmp_dir: dir} do
      code = ~S"""
      {:ok, server} = Agent.start_link(fn -> nil end)
      {:reductions, before} = Process.info(server, :reductions)
      other = Budget.new(:infinity)
      parent = self()

      {worker, monitor} =
        spawn_monitor(fn ->
          :ok = Budget.attach(budget)
          {:error, :attached} = Budget.attach(other)

          result = Agent.get(server, fn _ -> Enum.reduce(1..300_000, 0, &+/2) end)
          send(parent, {:result, result})

          receive do
            :closed -> {:error, :attached} = Budget.attach(other)
          end
        end)

      receive do
        {:result, 45_000_150_000} -> :ok
      end

      {:reductions, after_call} = Process.info(server, :reductions)
      true = after_call - before > limit
      {used, false} = Budget.close(budget)
      true = used in 1..limit
      send(worker, :closed)

      receive do
        {:DOWN, ^monitor, :process, ^worker, :normal} -> :ok
      end
      """

      {output, status} = run_budget(code, dir)
      assert status == 0, output
    end
  end

  defp run_budget(code, dir) do
    setup = """
    alias Kettlecorn.Budget
    limit = 100_000
    budget = Budget.new(limit)
    """

    runtime = TestRuntime.runtime()

    System.cmd(
      Path.join(runtime, "bin/kettlecorn-run"),
      ["--timeout", "30s", "-e", setup <> code],
      stderr_to_stdout: true,
      env: [{"KETTLECORN_RUNTIME", runtime}, {"XDG_CACHE_HOME", Path.join(dir, "cache")}]
    )
  end
end
