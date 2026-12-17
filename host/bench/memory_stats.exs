defmodule Bench.MemoryStats do
  def vm_count do
    count = String.to_integer(System.get_env("BENCH_VMS", "8"))
    if count < 1, do: raise("BENCH_VMS must be positive")
    count
  end

  # Launchers are children of erl_child_setup, which is a child of this BEAM.
  def launcher_pids do
    processes =
      for stat <- Path.wildcard("/proc/[0-9]*/stat"),
          {:ok, text} <- [File.read(stat)],
          # The command name is parenthesized and can contain spaces.
          [pid_comm, fields] <- [String.split(text, ") ", parts: 2)],
          [pid, comm] = String.split(pid_comm, " (", parts: 2),
          [_state, ppid | _] <- [String.split(fields)],
          into: %{},
          do: {pid, {comm, ppid}}

    beam = System.pid()

    for {pid, {"kettlecorn-laun" <> _, ppid}} <- processes,
        match?({_, ^beam}, processes[ppid]),
        do: pid
  end

  def rollups(pids) do
    for pid <- pids do
      rollup = File.read!("/proc/#{pid}/smaps_rollup")

      %{
        rss: kib(rollup, "Rss"),
        private: kib(rollup, "Private_Clean") + kib(rollup, "Private_Dirty"),
        pss: kib(rollup, "Pss")
      }
    end
  end

  def report(label, pids) do
    stats = rollups(pids)
    count = length(pids)
    sum_mib = fn key -> Enum.sum_by(stats, &Map.fetch!(&1, key)) / 1024 end
    pss = sum_mib.(:pss)

    :io.format(
      "~s (~B idle VMs): total PSS ~.1f MiB   per VM: RSS ~.1f MiB   private ~.1f MiB   PSS ~.1f MiB~n",
      [
        label,
        count,
        pss,
        sum_mib.(:rss) / count,
        sum_mib.(:private) / count,
        pss / count
      ]
    )
  end

  defp kib(text, name) do
    Enum.find_value(String.split(text, "\n"), fn line ->
      case String.split(line, [":", " ", "\t"], trim: true) do
        [^name, value, "kB"] -> String.to_integer(value)
        _ -> nil
      end
    end) || raise "missing #{name} in smaps_rollup"
  end
end
