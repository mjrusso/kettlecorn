defmodule Kettlecorn.Source.Report do
  @moduledoc false
  # Keep guest-provided names as strings to avoid creating atoms on the host.

  def decode(output) do
    case JSON.decode(output) do
      {:ok, %{"outcome" => "compiled", "digest" => digest} = report} when is_binary(digest) ->
        with {:ok, diagnostics} <- all(report["diagnostics"], &diagnostic/1),
             {:ok, calls} <- applications(report["calls"]) do
          {:ok, %{digest: digest, diagnostics: diagnostics, calls: calls}}
        end

      {:ok, %{"outcome" => "locked", "lock" => lock}} when is_binary(lock) ->
        {:ok, lock}

      {:ok, %{"outcome" => "failed", "diagnostics" => diagnostics}} ->
        with {:ok, diagnostics} <- all(diagnostics, &diagnostic/1),
             do: {:error, {:compile, diagnostics}}

      {:ok, %{"outcome" => "composed", "digest" => digest}} when is_binary(digest) ->
        {:ok, %{digest: digest}}

      {:ok, %{"outcome" => "inspected", "calls" => calls}} ->
        all(calls, &application/1)

      _ ->
        {:error,
         "unexpected launcher output: " <> inspect(binary_slice(output, 0, 200), limit: :infinity)}
    end
  end

  defp applications(nil), do: {:ok, nil}
  defp applications(calls), do: all(calls, &application/1)

  defp all(entries, parse) when is_list(entries) do
    parsed = Enum.map(entries, parse)
    if nil in parsed, do: {:error, "unexpected launcher report entry"}, else: {:ok, parsed}
  end

  defp all(_entries, _parse), do: {:error, "unexpected launcher report"}

  defp diagnostic(%{
         "severity" => severity,
         "file" => file,
         "line" => line,
         "column" => column,
         "message" => message
       })
       when severity in ["warning", "error"] and (is_binary(file) or is_nil(file)) and
              (is_integer(line) or is_nil(line)) and (is_integer(column) or is_nil(column)) and
              is_binary(message) do
    %{
      severity: if(severity == "error", do: :error, else: :warning),
      file: file,
      line: line,
      column: column,
      message: message
    }
  end

  defp diagnostic(_entry), do: nil

  defp application(%{"application" => name, "modules" => modules}) when is_binary(name) do
    case all(modules, &module/1) do
      {:ok, modules} -> %{application: name, modules: modules}
      {:error, _} -> nil
    end
  end

  defp application(_entry), do: nil

  defp module(%{
         "module" => name,
         "imports" => imports,
         "funs" => funs,
         "instructions" => instructions
       })
       when is_binary(name) do
    with {:ok, imports} <- all(imports, &call/1),
         {:ok, funs} <- all(funs, &call/1),
         {:ok, instructions} <- all(instructions, &instruction/1) do
      %{module: name, imports: imports, funs: funs, instructions: instructions}
    else
      {:error, _} -> nil
    end
  end

  defp module(_entry), do: nil

  defp call(%{"module" => module, "function" => function, "arity" => arity, "lines" => lines})
       when is_binary(module) and is_binary(function) and is_integer(arity) and arity >= 0 do
    if lines?(lines),
      do: %{module: module, function: function, arity: arity, lines: lines}
  end

  defp call(_entry), do: nil

  defp instruction(%{"name" => name, "lines" => lines}) when is_binary(name) do
    if lines?(lines), do: %{name: name, lines: lines}
  end

  defp instruction(_entry), do: nil

  defp lines?(lines), do: is_list(lines) and Enum.all?(lines, &(is_integer(&1) and &1 > 0))
end
