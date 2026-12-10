defmodule ForkSearch.Failure do
  @moduledoc """
  Saves a failure in a directory containing the starting checkpoint's
  archives and a `failure.etf` file. The file records the system, archive
  filenames, trusted digests, replay commands and first unused restore
  generation. Replays reserve generations in the same directory before
  restoring.

  Restoring needs the same runtime build and launch options that captured
  the checkpoint. Keep the directory private: archives contain guest memory.
  """

  alias ForkSearch.Checkpoint

  def save(dir, system, checkpoint, commands, pool) do
    File.mkdir_p!(dir)
    File.chmod!(dir, 0o700)
    checkpoint = Checkpoint.save_to(checkpoint, dir)

    data = %{
      system: system,
      checkpoint: checkpoint,
      commands: commands,
      next_generation: ForkSearch.Generations.watermark(pool)
    }

    File.write!(Path.join(dir, "failure.etf"), :erlang.term_to_binary(data))
    dir
  end

  # Load only trusted failure directories: they supply the archive digests,
  # the system module, and the commands.
  def load(dir) do
    data = dir |> Path.join("failure.etf") |> File.read!() |> :erlang.binary_to_term([:safe])
    %{data | checkpoint: Checkpoint.load(dir, data.checkpoint)}
  end
end
