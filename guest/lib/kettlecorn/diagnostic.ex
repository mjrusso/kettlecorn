defmodule Kettlecorn.Diagnostic do
  @moduledoc false

  def compilation(ok, diagnostics \\ []), do: %{ok: ok, diagnostics: diagnostics}

  def from(root, %{severity: severity, file: file, position: position, message: message}),
    do: new(root, severity, file, position, message)

  def new(root, severity, file, position, message) do
    {line, column} =
      case position do
        {line, column} -> {line, column}
        line when is_integer(line) and line > 0 -> {line, nil}
        _ -> {nil, nil}
      end

    file = if file, do: file |> IO.chardata_to_string() |> Path.relative_to(root)

    %{
      severity: if(severity == :error, do: :error, else: :warning),
      file: file,
      line: line,
      column: column,
      message: IO.chardata_to_string(message)
    }
  end
end
