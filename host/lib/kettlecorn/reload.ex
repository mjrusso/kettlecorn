defmodule Kettlecorn.Reload do
  @moduledoc false

  alias Kettlecorn.{Protocol, Runtime, Timeout, VM}
  alias Kettlecorn.Reload.Reply

  def run(vm, bundle, opts) do
    runtime = GenServer.call(vm, :runtime)
    timeout = Timeout.request(opts[:timeout])

    request = %{
      bundle: Path.expand(bundle),
      purge: opts[:purge],
      code_change: Enum.map(opts[:code_change], &Atom.to_string/1),
      timeout_ms: if(timeout.proxy == :infinity, do: nil, else: timeout.proxy)
    }

    with {:ok, frame} <- prepare(runtime, request) do
      vm
      |> VM.call_guest(frame, timeout.host)
      |> Reply.decode()
    end
  catch
    :exit, reason -> {:error, {:vm_down, reason}}
  end

  defp prepare(runtime, request) do
    Runtime.with_request_dir(fn work ->
      path = Path.join(work, "reload.etf")

      with {:ok, {output, status}} <-
             Runtime.request(runtime, "reload-request", request, work, ["--output", path]),
           :ok <- Runtime.Report.decode(output, status, &Reply.report/1),
           {:ok, payload} <- read_payload(path) do
        proxy_frame(payload)
      end
    end)
  end

  defp proxy_frame(payload) do
    case Protocol.proxy_call_frame(payload) do
      {:error, :too_large} -> {:error, "reload request exceeds 64 MiB"}
      result -> result
    end
  end

  defp read_payload(path) do
    case File.read(path) do
      {:ok, <<131, _::binary>> = payload} ->
        {:ok, payload}

      {:ok, _} ->
        {:error, "invalid launcher reload payload"}

      {:error, reason} ->
        {:error, "cannot read launcher reload payload: #{:file.format_error(reason)}"}
    end
  end
end
