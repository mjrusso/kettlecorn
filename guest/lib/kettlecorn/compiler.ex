defmodule Kettlecorn.Compiler do
  @moduledoc false

  @workspace "/compile"
  @sources @workspace <> "/src"
  @output @workspace <> "/output"

  def run do
    {:ok, _apps} = Application.ensure_all_started(:elixir)

    %{"erlang" => erlang, "elixir" => elixir} =
      @workspace |> Path.join("request.json") |> File.read!() |> JSON.decode!()

    @workspace
    |> Path.join("lib/*/ebin")
    |> Path.wildcard()
    |> Enum.each(&Code.prepend_path/1)

    File.mkdir!(@output)
    true = Code.prepend_path(@output)

    erlang = Enum.map(erlang, &Path.join(@sources, &1))
    elixir = Enum.map(elixir, &Path.join(@sources, &1))

    report =
      case compile(erlang, elixir) do
        {:ok, modules, diagnostics} ->
          if Enum.uniq(modules) == modules do
            %{ok: true, diagnostics: diagnostics}
          else
            duplicate = diagnostic(:error, nil, nil, "multiple sources define the same module")
            %{ok: false, diagnostics: [duplicate | diagnostics]}
          end

        {:error, diagnostics} ->
          %{ok: false, diagnostics: diagnostics}
      end

    File.write!(Path.join(@workspace, "report.json"), JSON.encode!(report))
    :erlang.halt()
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
         diagnostics ++ Enum.map(errors, &elixir_diagnostic/1) ++ elixir_warnings(warnings)}
    end
  end

  defp elixir_warnings(%{compile_warnings: compile, runtime_warnings: runtime}) do
    Enum.map(compile ++ runtime, &elixir_diagnostic/1)
  end

  defp elixir_diagnostic(diagnostic) do
    diagnostic(diagnostic.severity, diagnostic.file, diagnostic.position, diagnostic.message)
  end

  defp erlang_diagnostics(groups, severity) do
    for {file, entries} <- groups, {position, formatter, term} <- entries do
      diagnostic(severity, file, position, formatter.format_error(term))
    end
  end

  def diagnostic(severity, file, position, message, root \\ @sources) do
    {line, column} =
      case position do
        {line, column} -> {line, column}
        line when is_integer(line) and line > 0 -> {line, nil}
        _ -> {nil, nil}
      end

    file = if file, do: file |> IO.chardata_to_string() |> Path.relative_to(root)

    %{
      severity: severity,
      file: file,
      line: line,
      column: column,
      message: IO.chardata_to_string(message)
    }
  end
end
