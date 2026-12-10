defmodule Kettlecorn.VM.Checkpoint.Control do
  @moduledoc false

  @packet_bytes 8192
  def packet_bytes, do: @packet_bytes

  def connect(path) do
    :gen_tcp.connect(
      {:local, path},
      0,
      [
        :binary,
        packet: 4,
        packet_size: @packet_bytes,
        active: :once,
        send_timeout: 1_000,
        send_timeout_close: true
      ],
      5_000
    )
  end

  def send(nil, _message), do: {:error, :closed}

  def send(socket, message) do
    bytes = JSON.encode!(message)

    if byte_size(bytes) <= @packet_bytes,
      do: :gen_tcp.send(socket, bytes),
      else: {:error, :too_large}
  end
end

defmodule Kettlecorn.VM.Checkpoint.Control.Reply do
  @moduledoc false

  @packet_bytes Kettlecorn.VM.Checkpoint.Control.packet_bytes()
  @types %{
    "ready" => :ready,
    "armed" => :armed
  }
  @reasons %{
    "arm_rejected" => :arm_rejected,
    "not_paused" => :not_paused,
    "capture_refused" => :capture_refused,
    "open_resources" => :open_resources,
    "destination_exists" => :destination_exists,
    "write_failed" => :write_failed
  }

  def decode(bytes) when is_binary(bytes) and byte_size(bytes) <= @packet_bytes do
    with {:ok, %{"type" => type, "id" => id} = fields} <- JSON.decode(bytes),
         true <- is_integer(id) and id in 0..0xFFFF_FFFF do
      event(type, id, fields)
    else
      _ -> invalid()
    end
  end

  def decode(_), do: invalid()

  defp event("saved", id, %{"digest" => hex} = fields)
       when id > 0 and map_size(fields) == 3 and is_binary(hex) and byte_size(hex) == 64 do
    case Base.decode16(hex, case: :mixed) do
      {:ok, digest} -> {:ok, :saved, id, digest}
      :error -> invalid()
    end
  end

  defp event("failed", id, %{"reason" => reason} = fields)
       when id > 0 and map_size(fields) == 3 do
    case Map.fetch(@reasons, reason) do
      {:ok, reason} -> {:ok, :failed, id, reason}
      :error -> invalid()
    end
  end

  defp event(type, id, fields) when map_size(fields) == 2 do
    case Map.fetch(@types, type) do
      {:ok, event} when id > 0 or event == :ready -> {:ok, event, id, nil}
      _ -> invalid()
    end
  end

  defp event(_type, _id, _fields), do: invalid()

  defp invalid, do: {:error, :invalid_checkpoint_reply}
end
