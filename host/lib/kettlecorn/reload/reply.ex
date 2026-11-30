defmodule Kettlecorn.Reload.Reply do
  @moduledoc false

  @reload_reasons %{
    "old_code_in_use" => :old_code_in_use,
    "invalid_modules" => :invalid_modules,
    "module_conflict" => :module_conflict,
    "protected_application" => :protected_application,
    "not_loaded" => :not_loaded,
    "not_resumed" => :not_resumed,
    "no_process" => :no_process,
    "not_suspended" => :not_suspended,
    "code_change_failed" => :code_change_failed
  }

  def decode(
        {:ok,
         {:ok,
          %{
            "loaded" => loaded,
            "removed" => removed,
            "unchanged" => unchanged,
            "migrated" => migrated
          } = reply}}
      )
      when is_list(loaded) and is_list(removed) and is_integer(unchanged) and unchanged >= 0 and
             is_list(migrated) do
    if Enum.all?([loaded, removed, migrated], &string_list?/1),
      do: {:ok, %{loaded: loaded, removed: removed, unchanged: unchanged, migrated: migrated}},
      else: {:error, {:bad_reply, {:ok, reply}}}
  end

  def decode({:ok, {:error, fields} = reply}) do
    case rejection(fields) do
      :error -> {:error, {:bad_reply, reply}}
      error -> error
    end
  end

  def decode({:ok, other}), do: {:error, {:bad_reply, other}}
  def decode({:error, _} = error), do: error

  def report(%{"outcome" => "reload_request"}), do: :ok
  def report(%{"outcome" => "reload_rejected"} = report), do: rejection(report)
  def report(_report), do: :error

  defp rejection(%{"reason" => "incompatible_bundle", "details" => []}),
    do: {:error, :incompatible_bundle}

  defp rejection(%{"reason" => "invalid_request", "details" => []}),
    do: {:error, :invalid_request}

  defp rejection(%{"reason" => "not_written", "message" => message}) when is_binary(message),
    do: {:error, {:not_written, message}}

  defp rejection(%{"reason" => reason, "details" => names})
       when is_map_key(@reload_reasons, reason) do
    if string_list?(names), do: {:error, {@reload_reasons[reason], names}}, else: :error
  end

  defp rejection(_fields), do: :error

  defp string_list?([]), do: true
  defp string_list?([name | rest]) when is_binary(name), do: string_list?(rest)
  defp string_list?(_names), do: false
end
