defmodule Kettlecorn.Runtime.Report do
  @moduledoc false

  def decode(output, status, decode) do
    case JSON.decode(output) do
      {:ok, %{"outcome" => "error", "message" => message}} when is_binary(message) ->
        {:error, message}

      _ when status != 0 ->
        {:error, "launcher exited with status #{status}. See the host's stderr for diagnostics."}

      {:ok, report} ->
        case decode.(report) do
          :error -> unexpected_output(output)
          result -> result
        end

      {:error, _} ->
        unexpected_output(output)
    end
  end

  defp unexpected_output(output) do
    {:error,
     "unexpected launcher output: " <> inspect(binary_slice(output, 0, 200), limit: :infinity)}
  end
end
