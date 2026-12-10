defmodule ForkSearch.Guest do
  @moduledoc """
  Compiles a guest application from `guest/APP` with
  `Kettlecorn.Source.compile/2`, which runs the runtime's compiler in a
  guest VM, and returns the bundle directory to pass as `:app`.
  """

  @guest Path.expand("../../guest", __DIR__)
  @mods %{
    bank: "Elixir.Bank.Application",
    replicated_bank: "Elixir.ReplicatedBank.Application"
  }

  @spec compile(:bank | :replicated_bank, Path.t(), Path.t()) :: Path.t()
  def compile(app, runtime, out) do
    root = Path.join(@guest, Atom.to_string(app))

    sources =
      for path <- Path.wildcard(Path.join(root, "**/*.ex")),
          into: %{},
          do: {Path.join("lib", Path.relative_to(path, root)), File.read!(path)}

    opts = [app: app, mod: @mods[app], runtime: runtime, out: Path.join(out, "#{app}")]

    case Kettlecorn.Source.compile(sources, opts) do
      {:ok, %{dir: dir}} -> dir
      {:error, reason} -> raise "compiling guest/#{app} failed: #{inspect(reason)}"
    end
  end
end
