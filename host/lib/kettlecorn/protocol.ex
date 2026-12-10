defmodule Kettlecorn.Protocol do
  @moduledoc false
  alias Kettlecorn.ETF

  # Keep frame types and layouts in sync with c/include/kettlecorn.h and
  # PROTOCOL.md. split/3 checks guest lengths before assembling frames from
  # capped transport records; direct {:packet, 4} framing of guest data would
  # allocate the length claimed by the guest.

  # The flake records this version in each runtime's manifest. Bump it for
  # incompatible framing, envelope, event, proxy, boot, or cooked-app changes.
  @version_file Path.expand("../../PROTOCOL_VERSION", __DIR__)
  @external_resource @version_file
  @version @version_file |> File.read!() |> String.trim() |> String.to_integer()

  def version, do: @version

  # VM -> host
  @stdout 1
  @stderr 2
  @message 3
  @fatal 4
  @send_result 5
  # host -> VM
  @send 16
  @stdin 17
  @stdin_eof 19

  @target_name 0
  @target_pid 1
  @target_proxy 2
  @max_input 64 * 1024 * 1024
  @event_overhead 16 * :erlang.system_info(:wordsize)

  def max_input_size, do: @max_input

  @proxy "kettlecorn_proxy"

  def split(data, max, decoder \\ {:header, ""}), do: split_frames(data, max, decoder, [])

  defp split_frames(data, _max, {:header, header}, acc)
       when byte_size(header) + byte_size(data) < 4,
       do: {:ok, Enum.reverse(acc), {:header, header <> data}}

  defp split_frames(data, max, {:header, header}, acc) do
    needed = 4 - byte_size(header)
    <<part::binary-size(^needed), rest::binary>> = data
    <<length::32>> = header <> part

    if length > max,
      do: {:error, {:frame_too_large, length}},
      else: split_frames(rest, max, {:body, length, []}, acc)
  end

  defp split_frames(<<>>, _max, {:body, remaining, _chunks} = decoder, acc)
       when remaining > 0,
       do: {:ok, Enum.reverse(acc), decoder}

  # Matching a growing body binary forces its next append to copy all prior bytes.
  defp split_frames(data, _max, {:body, remaining, chunks}, acc)
       when byte_size(data) < remaining,
       do: {:ok, Enum.reverse(acc), {:body, remaining - byte_size(data), [data | chunks]}}

  defp split_frames(data, max, {:body, remaining, chunks}, acc) do
    <<part::binary-size(^remaining), rest::binary>> = data
    body = [part | chunks] |> Enum.reverse() |> :erlang.iolist_to_binary()
    split_frames(rest, max, {:header, ""}, [body | acc])
  end

  def frame(body), do: [<<:erlang.iolist_size(body)::32>> | body]

  def decode(body, max_bytes), do: body |> decode(max_bytes, nil) |> elem(0)

  def decode(<<@message, etf::binary>>, max_bytes, vm) do
    case ETF.decode_with_size(etf, max_bytes: max_bytes, vm: vm) do
      {:ok, term, size} -> {envelope(term), size + @event_overhead}
      {:error, reason} -> {{:error, reason}, 0}
    end
  end

  def decode(body, _max_bytes, _vm),
    do: {decode_raw(body), :binary.referenced_byte_size(body) + @event_overhead}

  defp decode_raw(<<@stdout, data::binary>>), do: {:stdout, data}
  defp decode_raw(<<@stderr, data::binary>>), do: {:stderr, data}
  defp decode_raw(<<@fatal, text::binary>>), do: {:fatal, text}
  defp decode_raw(<<@send_result, id::32, status>>), do: {:send_result, id, send_status(status)}
  defp decode_raw(_other), do: :unknown

  # Every reply must encode within the input limit, including an error
  # reply. The Rust client has the same bound.
  defguardp is_reply_token(to) when is_binary(to) and byte_size(to) <= 256

  defp envelope(%{type: :vm_message, data: data}), do: {:message, data}

  defp envelope(%{type: :host_call, reply_to: to, name: name, args: args})
       when is_reply_token(to) and is_binary(name) and is_map(args) do
    if String.valid?(name), do: {:host_call, to, name, args}, else: {:rejected_host_call, to}
  end

  # A reply token with a malformed request: the host answers with an error.
  defp envelope(%{type: :host_call, reply_to: to}) when is_reply_token(to),
    do: {:rejected_host_call, to}

  defp envelope(%{type: :host_call_cancel, reply_to: to}) when is_binary(to),
    do: {:host_call_cancel, to}

  defp envelope(%{type: :kettlecorn, event: :boot_ready}), do: :boot_ready
  defp envelope(%{type: :kettlecorn, event: :boot_failed}), do: :boot_failed

  defp envelope(%{type: :kettlecorn, event: :proxy_reply, id: id, result: result}),
    do: {:proxy_reply, id, proxy_result(result)}

  defp envelope(%{type: :kettlecorn, event: :proxy_timeout, id: id}) when id in 1..0xFFFF_FFFF,
    do: {:proxy_timeout, id}

  defp envelope(%{type: :kettlecorn, event: :late_load, module: module}) when is_binary(module),
    do: {:late_load, module}

  defp envelope(%{type: :kettlecorn, event: _}), do: :unknown
  defp envelope(other), do: {:error, {:unknown_envelope, other}}

  def message_frame!(target, payload) do
    {kind, name} = encode_target(target)
    frame!(encode(kind, name, payload))
  end

  defp frame!(result) do
    case result do
      {:ok, frame} ->
        frame

      {:error, :function} ->
        raise ArgumentError, "payloads sent to the guest cannot contain functions"

      {:error, :too_large} ->
        raise ArgumentError, "host frames cannot exceed 64 MiB"
    end
  end

  defp encode(kind, name, payload) do
    if contains_fun?(payload),
      do: {:error, :function},
      else: encoded_frame(kind, name, :erlang.term_to_binary(payload))
  end

  def proxy_call_frame(etf), do: encoded_frame(@target_proxy, @proxy, etf)

  defp encoded_frame(kind, name, etf) do
    with :ok <- check_size(10 + byte_size(name) + byte_size(etf)),
         do: {:ok, {kind, name, etf}}
  end

  def send_frame(id, {kind, name, etf}),
    do: [<<@send, id::32, kind, byte_size(name)::32>>, name, etf]

  def call_frame!(target, request, proxy_timeout) do
    encode(@target_proxy, @proxy, %{
      "kind" => "call",
      "target" => target,
      "request" => request,
      "proxy_timeout_ms" => proxy_timeout
    })
    |> frame!()
  end

  def checkpoint_frame(id),
    do: send_frame(id, call_frame!("kettlecorn_snapshot", {"checkpoint", id}, :infinity))

  def cast_frame!(target, request),
    do:
      frame!(
        encode(@target_proxy, @proxy, %{
          "kind" => "cast",
          "target" => target,
          "request" => request
        })
      )

  def reply_frame!(reply_to, result), do: frame!(encode_reply(reply_to, result))

  def encode_reply(reply_to, result) when is_binary(reply_to),
    do: encode(@target_pid, reply_to, result)

  def encode_reply(_reply_to, _result), do: raise(ArgumentError, "reply_to must be a binary")

  # The guest's safe decoder accepts export funs of its own modules, which would
  # let host data carry a callable such as &Code.eval_string/1.
  defp contains_fun?(term) when is_function(term), do: true
  defp contains_fun?(term) when is_tuple(term), do: term |> Tuple.to_list() |> contains_fun?()
  # :maps.to_list/1 reads a struct's fields, as ETF encodes them, without its
  # Enumerable implementation.
  defp contains_fun?(term) when is_map(term), do: term |> :maps.to_list() |> contains_fun?()
  defp contains_fun?([head | tail]), do: contains_fun?(head) or contains_fun?(tail)
  defp contains_fun?(_term), do: false

  defp check_size(size) when size <= @max_input, do: :ok
  defp check_size(_size), do: {:error, :too_large}

  def stdin_frame(data) do
    result =
      with :ok <- check_size(1 + :erlang.iolist_size(data)),
           do: {:ok, [<<@stdin>>, :erlang.iolist_to_binary(data)]}

    frame!(result)
  end

  def stdin_eof_frame, do: [<<@stdin_eof>>]

  defp encode_target(name) when is_binary(name), do: {@target_name, name}
  defp encode_target(%Kettlecorn.Pid{etf: etf}) when is_binary(etf), do: {@target_pid, etf}
  defp encode_target(_target), do: raise(ArgumentError, "invalid guest target")

  defp proxy_result({:ok, _value} = ok), do: ok
  defp proxy_result({:error, _reason} = error), do: error
  defp proxy_result(other), do: {:error, {:bad_reply, other}}

  # enum kettlecorn_send_status in c/include/kettlecorn.h.
  defp send_status(0), do: :ok
  defp send_status(1), do: {:error, :noproc}
  defp send_status(2), do: {:error, :bad_payload}
  defp send_status(_), do: {:error, :bad_request}
end
