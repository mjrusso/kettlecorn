defmodule ForkSearch.Checkpoint do
  @moduledoc false

  @enforce_keys [:dir]
  defstruct [:dir, archives: [], host: nil]

  @type archive :: %{
          required(:file) => String.t(),
          required(:digest) => binary(),
          optional(:name) => String.t()
        }
  @type t :: %__MODULE__{dir: Path.t(), archives: [archive()], host: map() | nil}

  def capture(parent, fun) do
    File.mkdir_p!(parent)
    dir = create_directory(parent)

    try do
      fun.(%__MODULE__{dir: dir})
    catch
      kind, reason ->
        File.rm_rf!(dir)
        :erlang.raise(kind, reason, __STACKTRACE__)
    end
  end

  defp create_directory(parent) do
    dir = Path.join(parent, "cut-#{System.unique_integer([:positive])}")

    case File.mkdir(dir) do
      :ok -> dir
      {:error, :eexist} -> create_directory(parent)
      {:error, reason} -> raise File.Error, reason: reason, action: "make directory", path: dir
    end
  end

  def path(checkpoint, archive), do: Path.join(checkpoint.dir, archive.file)

  def save_to(%__MODULE__{dir: source, archives: archives, host: host}, dir) do
    File.cp_r!(source, dir)
    %{archives: archives, host: host}
  end

  def load(dir, %{archives: archives, host: host}),
    do: %__MODULE__{dir: dir, archives: archives, host: host}

  def discard(%__MODULE__{dir: dir}) do
    File.rm_rf!(dir)
    :ok
  end
end
