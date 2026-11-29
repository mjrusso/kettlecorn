defmodule Kettlecorn.Compiler do
  @moduledoc false

  alias Kettlecorn.{Diagnostic, Job}

  @workspace "/compile"
  @sources @workspace <> "/src"
  @output @workspace <> "/output"

  def run, do: Job.run(@workspace, &build/1)

  defp build(%{"erlang" => erlang, "elixir" => elixir}) do
    @workspace
    |> Path.join("lib/*/ebin")
    |> Path.wildcard()
    |> Enum.each(&Code.prepend_path/1)

    File.mkdir!(@output)
    true = Code.prepend_path(@output)

    erlang = Enum.map(erlang, &Path.join(@sources, &1))
    elixir = Enum.map(elixir, &Path.join(@sources, &1))

    case compile(erlang, elixir) do
      {:ok, modules, diagnostics} ->
        if Enum.uniq(modules) == modules do
          Job.compilation(true, diagnostics)
        else
          duplicate =
            Diagnostic.new(@sources, :error, nil, nil, "multiple sources define the same module")

          Job.compilation(false, [duplicate | diagnostics])
        end

      {:error, diagnostics} ->
        Job.compilation(false, diagnostics)
    end
  end

  defp compile(erlang, elixir) do
    {modules, diagnostics} =
      Enum.reduce(erlang, {[], []}, fn path, {modules, diagnostics} ->
        case :compile.file(String.to_charlist(path), [
               :return_errors,
               :return_warnings,
               {:outdir, String.to_charlist(@output)},
               {:i, String.to_charlist(Path.dirname(path))}
             ]) do
          {:ok, module, warnings} ->
            {[module | modules], [erlang_diagnostics(warnings, :warning) | diagnostics]}

          {:error, errors, warnings} ->
            {modules,
             [
               [erlang_diagnostics(errors, :error), erlang_diagnostics(warnings, :warning)]
               | diagnostics
             ]}
        end
      end)

    diagnostics = diagnostics |> Enum.reverse() |> List.flatten()

    if Enum.any?(diagnostics, &(&1.severity == :error)),
      do: {:error, diagnostics},
      else: compile_elixir(elixir, modules, diagnostics)
  end

  defp compile_elixir([], modules, diagnostics), do: {:ok, modules, diagnostics}

  defp compile_elixir(paths, modules, diagnostics) do
    case Kernel.ParallelCompiler.compile_to_path(paths, @output, return_diagnostics: true) do
      {:ok, compiled, warnings} ->
        {:ok, modules ++ compiled, diagnostics ++ elixir_warnings(warnings)}

      {:error, errors, warnings} ->
        {:error,
         diagnostics ++
           Enum.map(errors, &Diagnostic.from(@sources, &1)) ++ elixir_warnings(warnings)}
    end
  end

  defp elixir_warnings(%{compile_warnings: compile, runtime_warnings: runtime}) do
    Enum.map(compile ++ runtime, &Diagnostic.from(@sources, &1))
  end

  defp erlang_diagnostics(groups, severity) do
    for {file, entries} <- groups, {position, formatter, term} <- entries do
      Diagnostic.new(@sources, severity, file, position, formatter.format_error(term))
    end
  end
end
