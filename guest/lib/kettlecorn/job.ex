defmodule Kettlecorn.Job do
  @moduledoc false

  alias Kettlecorn.{Compiler, Inspector, Packages, ProjectCompiler}

  @workspace "/job"

  def workspace, do: @workspace

  def run([job]) do
    report = execute(job)
    File.write!(Path.join(@workspace, "report.json"), report)
    :erlang.halt()
  end

  defp jobs do
    %{
      ~c"compile" => &Compiler.compile/1,
      ~c"compile_project" => &ProjectCompiler.compile/1,
      ~c"requirements" => &ProjectCompiler.read_requirements/1,
      ~c"plan_packages" => &Packages.plan/1,
      ~c"download_packages" => &Packages.download/1,
      ~c"resolve_packages" => &Packages.resolve/1,
      ~c"inspect" => &Inspector.inspect_beams/1
    }
  end

  defp execute(job) do
    job |> report() |> JSON.encode!()
  rescue
    _ -> ~s({"error":"the guest could not encode its report"})
  end

  defp report(job) do
    {:ok, _apps} = Application.ensure_all_started(:elixir)
    request = @workspace |> Path.join("request.json") |> File.read!() |> JSON.decode!()
    jobs() |> Map.fetch!(job) |> then(& &1.(request))
  rescue
    error -> %{error: Exception.message(error)}
  catch
    kind, reason -> %{error: Exception.format_banner(kind, reason)}
  end
end
