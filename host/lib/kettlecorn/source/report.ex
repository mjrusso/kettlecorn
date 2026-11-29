defmodule Kettlecorn.Source.Report do
  @moduledoc false
  # Keep guest-provided names as strings to avoid creating atoms on the host.

  def decode(output), do: Kettlecorn.Runtime.Report.decode(output, 0, &legacy/1)

  defp legacy(%{"outcome" => "locked"} = report), do: locked(report)
  defp legacy(%{"outcome" => "composed"} = report), do: composed(report)
  defp legacy(%{"outcome" => "inspected"} = report), do: inspected(report)
  defp legacy(report), do: compiled(report)

  def compiled(%{"outcome" => "compiled", "digest" => digest} = report)
      when is_binary(digest) do
    with {:ok, diagnostics} <- all(report["diagnostics"], &diagnostic/1),
         {:ok, calls} <- applications(report["calls"]) do
      {:ok, %{digest: digest, diagnostics: diagnostics, calls: calls}}
    end
  end

  def compiled(report), do: failure(report)

  def locked(%{"outcome" => "locked", "lock" => lock}) when is_binary(lock), do: {:ok, lock}
  def locked(report), do: failure(report)

  def composed(%{"outcome" => "composed", "digest" => digest}) when is_binary(digest),
    do: {:ok, %{digest: digest}}

  def composed(_report), do: :error

  def inspected(%{"outcome" => "inspected", "calls" => calls}), do: all(calls, &application/1)
  def inspected(report), do: failure(report)

  defp failure(%{"outcome" => "failed", "diagnostics" => diagnostics}) do
    with {:ok, diagnostics} <- all(diagnostics, &diagnostic/1),
         do: {:error, {:compile, diagnostics}}
  end

  defp failure(_report), do: :error

  defp applications(nil), do: {:ok, nil}
  defp applications(calls), do: all(calls, &application/1)

  defp all(entries, parse) when is_list(entries) do
    entries
    |> Enum.reduce_while({:ok, []}, fn entry, {:ok, parsed} ->
      case parse.(entry) do
        {:ok, value} -> {:cont, {:ok, [value | parsed]}}
        :error -> {:halt, :error}
      end
    end)
    |> case do
      {:ok, parsed} -> {:ok, Enum.reverse(parsed)}
      :error -> :error
    end
  end

  defp all(_entries, _parse), do: :error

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
    {:ok,
     %{
       severity: if(severity == "error", do: :error, else: :warning),
       file: file,
       line: line,
       column: column,
       message: message
     }}
  end

  defp diagnostic(_entry), do: :error

  defp application(%{"application" => name, "modules" => modules, "resource" => resource})
       when is_binary(name) do
    with {:ok, modules} <- all(modules, &module/1),
         {:ok, resource} <- resource(resource) do
      {:ok, %{application: name, modules: modules, resource: resource}}
    end
  end

  defp application(%{"application" => name, "modules" => modules}) when is_binary(name),
    do:
      application(%{
        "application" => name,
        "modules" => modules,
        "resource" => %{"status" => "invalid"}
      })

  defp application(_entry), do: :error

  defp resource(%{"status" => "invalid"}), do: {:ok, :invalid}
  defp resource(%{"status" => "non_ascii"}), do: {:ok, :non_ascii}

  defp resource(%{
         "status" => "valid",
         "applications" => apps,
         "optional_applications" => optional,
         "included_applications" => included,
         "start_phases" => phases,
         "start_module" => start
       })
       when is_boolean(included) and is_boolean(phases) do
    with :ok <- validate_app_names(apps, optional),
         {:ok, start} <- start_module(start) do
      {:ok,
       %{
         applications: apps,
         optional_applications: optional,
         included_applications: included,
         start_phases: phases,
         start_module: start
       }}
    end
  end

  defp resource(_entry), do: :error

  defp validate_app_names(apps, optional),
    do: if(app_names?(apps) and app_names?(optional), do: :ok, else: :error)

  defp app_names?(nil), do: true
  defp app_names?(names) when is_list(names), do: Enum.all?(names, &is_binary/1)
  defp app_names?(_names), do: false

  defp start_module(%{"kind" => "absent"}), do: {:ok, :absent}
  defp start_module(%{"kind" => "invalid"}), do: {:ok, :invalid}

  defp start_module(%{"kind" => "module", "name" => name}) when is_binary(name),
    do: {:ok, {:module, name}}

  defp start_module(_entry), do: :error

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
      {:ok, %{module: name, imports: imports, funs: funs, instructions: instructions}}
    end
  end

  defp module(_entry), do: :error

  defp call(%{"module" => module, "function" => function, "arity" => arity, "lines" => lines})
       when is_binary(module) and is_binary(function) and is_integer(arity) and arity >= 0 do
    if lines?(lines),
      do: {:ok, %{module: module, function: function, arity: arity, lines: lines}},
      else: :error
  end

  defp call(_entry), do: :error

  defp instruction(%{"name" => name, "lines" => lines}) when is_binary(name) do
    if lines?(lines), do: {:ok, %{name: name, lines: lines}}, else: :error
  end

  defp instruction(_entry), do: :error

  defp lines?(lines), do: is_list(lines) and Enum.all?(lines, &(is_integer(&1) and &1 > 0))
end
