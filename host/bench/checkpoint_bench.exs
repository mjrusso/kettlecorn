defmodule CheckpointBench do
  def seed!(vm) do
    code = """
    :persistent_term.put(:checkpoint_bench, 42)
    File.write!("/tmp/checkpoint-bench", "saved")
    """

    {:ok, %{"value" => :ok}} = Kettlecorn.eval(vm, code)
    :ok
  end

  def verify!(vm) do
    code = ~S|{:persistent_term.get(:checkpoint_bench), File.read!("/tmp/checkpoint-bench")}|
    {:ok, %{"value" => {42, "saved"}}} = Kettlecorn.eval(vm, code)
    :ok
  end

  def run(jobs, time) do
    suite =
      Benchee.run(jobs,
        time: time,
        warmup: 0,
        memory_time: 0,
        percentiles: [50, 95, 99],
        print: [fast_warning: false]
      )

    for %{name: name, run_time_data: %{statistics: stats}} <- suite.scenarios,
        stats.sample_size > 0 do
      p95_ms = stats.percentiles[95] / 1_000_000
      IO.puts("#{name}: p95 #{Float.round(p95_ms, 2)} ms (#{stats.sample_size} samples)")
    end
  end
end
