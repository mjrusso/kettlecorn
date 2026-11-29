defmodule Kettlecorn.Job do
  @moduledoc false

  def compilation(ok, diagnostics \\ []), do: %{ok: ok, diagnostics: diagnostics}

  def run(workspace, job) do
    report = execute(workspace, job)
    File.write!(Path.join(workspace, "report.json"), report)
    :erlang.halt()
  end

  defp execute(workspace, job) do
    workspace |> report(job) |> JSON.encode!()
  rescue
    _ -> ~s({"error":"the guest could not encode its report"})
  end

  defp report(workspace, job) do
    {:ok, _apps} = Application.ensure_all_started(:elixir)
    request = workspace |> Path.join("request.json") |> File.read!() |> JSON.decode!()
    job.(request)
  rescue
    error -> %{error: Exception.message(error)}
  catch
    kind, reason -> %{error: Exception.format_banner(kind, reason)}
  end
end
