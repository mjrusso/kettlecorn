defmodule Kettlecorn.PropertyTest do
  # Properties of the parsers of guest output, which is untrusted: they must
  # decode what OTP encodes, and never raise, hang or create atoms on
  # anything else. Not async: the atom-table checks need a quiet VM.
  use ExUnit.Case, async: false
  use ExUnitProperties

  alias Kettlecorn.{ETF, Pid, Protocol, Runtime}
  alias Kettlecorn.Reload.Reply
  alias Kettlecorn.Source.Report
  alias Kettlecorn.VM.Checkpoint.Control.Reply, as: CheckpointReply
  alias Kettlecorn.VM.HostCalls

  # Loading a module creates atoms: load everything the decoders (and these
  # properties) can touch before measuring the atom table.
  setup_all do
    for app <- [:kettlecorn, :stream_data, :ex_unit, :elixir],
        do: app |> Application.spec(:modules) |> Code.ensure_all_loaded()

    # JSON.decode/1 calls Erlang's :json.
    Code.ensure_loaded!(:json)
    :ok
  end

  # Plain data (what a guest legitimately sends): no pids, ports, refs or funs.
  defp plain_term do
    leaf =
      one_of([
        integer(),
        integer(-(2 ** 80)..(2 ** 80)),
        float(),
        binary(),
        bitstring(),
        string(:printable),
        member_of([:ok, :error, true, false, nil, :"with space", :héllo])
      ])

    tree(leaf, fn child ->
      one_of([
        list_of(child, max_length: 5),
        child |> list_of(max_length: 4) |> map(&List.to_tuple/1),
        map_of(child, child, max_length: 4),
        nonempty(list_of(child, max_length: 3)) |> map(&improper/1)
      ])
    end)
  end

  defp improper(list), do: Enum.reduce(Enum.drop(list, 1), hd(list), &[&1 | &2])

  property "rejects malformed live checkpoint control replies without creating atoms" do
    check all(
            id <-
              one_of([integer(-1000..-1), integer(0x1_0000_0000..0x1_0000_1000), string(:ascii)]),
            unknown <- string(?0..?9, min_length: 1),
            hex <- string(?0..?9, length: 63),
            bytes <- binary(),
            event <- member_of(["armed", "ready"])
          ) do
      wrong_id = JSON.encode!(%{"type" => event, "id" => id})
      wrong_type = JSON.encode!(%{"type" => unknown, "id" => 1})
      wrong_reason = JSON.encode!(%{"type" => "failed", "id" => 1, "reason" => unknown})

      wrong_digest = JSON.encode!(%{"type" => "saved", "id" => 1, "digest" => "z" <> hex})

      before = :erlang.system_info(:atom_count)
      assert {:error, :invalid_checkpoint_reply} = CheckpointReply.decode(wrong_digest)
      assert {:error, :invalid_checkpoint_reply} = CheckpointReply.decode(wrong_id)
      assert {:error, :invalid_checkpoint_reply} = CheckpointReply.decode(wrong_type)
      assert {:error, :invalid_checkpoint_reply} = CheckpointReply.decode(wrong_reason)
      assert {:error, :invalid_checkpoint_reply} = CheckpointReply.decode(<<0, bytes::binary>>)
      assert :erlang.system_info(:atom_count) == before
    end
  end

  @tag :integration
  @tag :tmp_dir
  @tag timeout: 120_000
  property "restore rejects malformed snapshots without booting a VM", %{tmp_dir: tmp} do
    opts = TestRuntime.opts()
    valid = Path.join(tmp, "valid.kc")
    corrupt = Path.join(tmp, "corrupt.kc")
    assert {:ok, digest} = Kettlecorn.save_boot_checkpoint(valid, opts)
    assert {:ok, vm} = Kettlecorn.start([checkpoint: {valid, digest, 1}] ++ opts)
    Kettlecorn.stop(vm)
    size = File.stat!(valid).size
    restore = [checkpoint: {corrupt, digest, 2}] ++ opts

    check all(
            offset <- one_of([integer(0..57), integer(58..(size - 1))]),
            mask <- integer(1..255),
            max_runs: 12
          ) do
      File.cp!(valid, corrupt)
      File.chmod!(corrupt, 0o600)
      {:ok, file} = :file.open(corrupt, [:binary, :read, :write])
      {:ok, <<byte>>} = :file.pread(file, offset, 1)
      :ok = :file.pwrite(file, offset, <<Bitwise.bxor(byte, mask)>>)
      :ok = :file.close(file)

      assert {:error, {:vm_down, {:exit_status, _, _diagnostic}}} = Kettlecorn.start(restore)
    end
  end

  property "decodes plain data exactly as binary_to_term does" do
    check all(term <- plain_term(), compressed <- boolean()) do
      opts = if compressed, do: [:compressed], else: []
      assert ETF.decode(:erlang.term_to_binary(term, opts)) == {:ok, term}
    end
  end

  property "retained binary allocations fit the reported memory budget" do
    check all(
            term <- plain_term(),
            pids <- list_of(pid_encoding(), max_length: 4),
            atoms <- list_of(unknown_atom_encoding(), min_length: 1, max_length: 3),
            payload <- binary(min_length: 128, max_length: 512),
            compressed <- boolean(),
            max_bytes <- integer(0..4096),
            padding <- integer(0..8192)
          ) do
      <<131, data::binary>> = encode_memory_term(term, pids, atoms, payload)

      etf =
        if compressed,
          do: <<131, 80, byte_size(data)::32, :zlib.compress(data)::binary>>,
          else: <<131, data::binary>>

      # The input may be a slice of a larger binary.
      etf = binary_part(:binary.copy(<<0>>, padding) <> etf, padding, byte_size(etf))

      input_bytes = if compressed, do: byte_size(data), else: byte_size(etf)

      case decode_with_retention(etf, max_bytes) do
        {{:ok, decoded, reported}, retained} ->
          assert decoded ==
                   {term, Enum.map(pids, &%Pid{etf: &1}), Enum.map(atoms, &elem(&1, 1)), payload}

          assert input_bytes <= reported
          assert retained <= reported
          assert reported <= max_bytes

        {{:error, :too_large}, _retained} ->
          :ok
      end
    end
  end

  defp pid_encoding do
    utf8 = String.duplicate("😀", 255)
    latin1 = :binary.copy(<<233>>, 255)
    ascii = String.duplicate("n", 255)

    nodes = [
      <<118, byte_size(utf8)::16, utf8::binary>>,
      <<100, 255::16, latin1::binary>>,
      <<119, 255, ascii::binary>>,
      <<115, 255, latin1::binary>>
    ]

    gen all({tag, bytes} <- member_of([{88, 12}, {103, 9}]), node <- member_of(nodes)) do
      <<131, tag, node::binary, 0::size(bytes * 8)>>
    end
  end

  defp unknown_atom_encoding do
    gen all(
          suffix <- string(:alphanumeric, min_length: 8, max_length: 20),
          count <- integer(64..96),
          tag <- member_of([100, 115, 118, 119])
        ) do
      latin1 = "kettlecorn_mem_" <> suffix <> :binary.copy(<<233>>, count)
      utf8 = :unicode.characters_to_binary(latin1, :latin1)
      name = if tag in [100, 115], do: latin1, else: utf8

      encoded =
        if tag in [100, 118],
          do: <<tag, byte_size(name)::16, name::binary>>,
          else: <<tag, byte_size(name), name::binary>>

      {encoded, {:unknown_atom, utf8}}
    end
  end

  defp encode_memory_term(term, pids, atoms, payload) do
    <<131, plain::binary>> = :erlang.term_to_binary(term)
    handles = IO.iodata_to_binary(Enum.map(pids, fn <<131, handle::binary>> -> handle end))
    names = IO.iodata_to_binary(Enum.map(atoms, &elem(&1, 0)))

    <<131, 104, 4, plain::binary, 108, length(pids)::32, handles::binary, 106, 108,
      length(atoms)::32, names::binary, 106, 109, byte_size(payload)::32, payload::binary>>
  end

  defp decode_with_retention(encoded, max_bytes) do
    owner = self()

    {pid, ref} =
      spawn_monitor(fn ->
        measure_retention(owner, ETF.decode_with_size(encoded, max_bytes: max_bytes))
      end)

    assert_receive {^pid, result, retained}, 1_000
    Process.demonitor(ref, [:flush])
    {result, retained}
  end

  # The worker excludes generator data; its tail call drops the input before GC.
  defp measure_retention(owner, result) do
    :erlang.garbage_collect()
    {:binary, binaries} = Process.info(self(), :binary)
    retained = binaries |> Enum.uniq_by(&elem(&1, 0)) |> Enum.map(&elem(&1, 1)) |> Enum.sum()
    send(owner, {self(), result, retained})
  end

  # minor_version 0 encodes atoms as latin1 ATOM_EXT/SMALL_ATOM_EXT where it
  # can (and floats as FLOAT_EXT, which the decoder rejects: OTP no longer
  # produces it by default).
  property "decodes atoms in their latin1 and UTF-8 encodings" do
    long = String.to_atom(String.duplicate("é", 255))

    check all(
            atom <- member_of([:ok, :héllo, :"with space", long, :日本]),
            minor <- member_of([0, 1, 2])
          ) do
      assert ETF.decode(:erlang.term_to_binary([atom], minor_version: minor)) == {:ok, [atom]}
    end
  end

  property "pids, references and ports anywhere in data decode to handles" do
    handles = [{self(), :pid}, {make_ref(), :reference}, {hd(Port.list()), :port}]

    check all(
            data <- plain_term(),
            {term, kind} <- member_of(handles),
            vm <- member_of([nil, self()]),
            compressed <- boolean(),
            wrap <- member_of([&[&1, data], &{data, &1}, &%{data => &1}])
          ) do
      expected =
        case kind do
          :pid -> %Kettlecorn.Pid{etf: :erlang.term_to_binary(term), vm: vm}
          kind -> %Kettlecorn.Opaque{type: kind}
        end

      encoded = :erlang.term_to_binary(wrap.(term), if(compressed, do: [:compressed], else: []))
      assert ETF.decode(encoded, vm: vm) == {:ok, wrap.(expected)}
    end
  end

  property "maps naming a struct module anywhere in data decode as Kettlecorn.Struct" do
    check all(
            data <- plain_term(),
            module <- member_of([URI, File.Stream, Kettlecorn.Pid, Kettlecorn.Struct, nil]),
            fields <-
              map(
                list_of(tuple({member_of([:path, :etf, :module, :fields]), plain_term()}),
                  max_length: 3
                ),
                &Map.new/1
              ),
            wrap <- member_of([&[&1, data], &{data, &1}, &%{data => &1}, &%{key: &1}])
          ) do
      struct = Map.put(fields, :__struct__, module)
      expected = %Kettlecorn.Struct{module: module, fields: fields}
      assert ETF.decode(:erlang.term_to_binary(wrap.(struct))) == {:ok, wrap.(expected)}
    end
  end

  property "to_json returns data that JSON encodes and decodes unchanged, or an error" do
    check all(
            data <- plain_term(),
            wrap <- member_of([& &1, &[&1, self()], &%{key: &1, other: make_ref()}])
          ) do
      {:ok, term} = ETF.decode(:erlang.term_to_binary(wrap.(data)))

      case ETF.to_json(term) do
        {:ok, json} -> assert JSON.decode!(JSON.encode!(json)) == json
        {:error, _reason} -> :ok
      end
    end
  end

  property "never raises on arbitrary bytes, and creates no atoms" do
    check all(bytes <- binary(), max_runs: 500) do
      before = :erlang.system_info(:atom_count)
      assert_result(ETF.decode(<<131>> <> bytes))
      assert_result(ETF.decode(bytes))
      assert :erlang.system_info(:atom_count) == before
    end
  end

  property "never raises on corrupted encodings of real terms, and creates no atoms" do
    check all(
            term <- plain_term(),
            encoded = :erlang.term_to_binary(term),
            position <- integer(0..max(byte_size(encoded) - 1, 0)),
            byte <- integer(0..255),
            cut <- integer(1..byte_size(encoded))
          ) do
      before = :erlang.system_info(:atom_count)
      <<prefix::binary-size(^position), _, suffix::binary>> = encoded
      assert_result(ETF.decode(prefix <> <<byte>> <> suffix))
      assert_result(ETF.decode(binary_part(encoded, 0, cut)))
      assert :erlang.system_info(:atom_count) == before
    end
  end

  property "never raises on corrupted encodings of pids, references, ports and funs" do
    encodings =
      for term <- [self(), make_ref(), hd(Port.list()), fn -> :x end, {self(), [make_ref()]}],
          opts <- [[], [:compressed]],
          do: :erlang.term_to_binary(term, opts)

    check all(
            encoded <- member_of(encodings),
            position <- integer(0..(byte_size(encoded) - 1)),
            byte <- integer(0..255),
            cut <- integer(1..byte_size(encoded))
          ) do
      <<prefix::binary-size(^position), _, suffix::binary>> = encoded
      assert_result(ETF.decode(prefix <> <<byte>> <> suffix))
      assert_result(ETF.decode(binary_part(encoded, 0, cut)))
    end
  end

  property "unknown atoms come back as {:unknown_atom, name}, without being created" do
    check all(suffix <- string(:alphanumeric, min_length: 8, max_length: 20)) do
      name = "kettlecorn_property_" <> suffix
      # ATOM_UTF8_EXT, built by hand so that the atom never exists here.
      encoded = <<131, 118, byte_size(name)::16, name::binary>>
      before = :erlang.system_info(:atom_count)
      assert ETF.decode(encoded) == {:ok, {:unknown_atom, name}}
      assert :erlang.system_info(:atom_count) == before
    end
  end

  property "message envelopes decode to their kind" do
    check all(data <- plain_term()) do
      decode = &Protocol.decode(<<3, :erlang.term_to_binary(&1)::binary>>, 64 * 1024 * 1024)

      assert decode.(%{type: :vm_message, data: data}) == {:message, data}

      assert decode.(%{type: :host_call, reply_to: "to", name: "name", args: %{"a" => data}}) ==
               {:host_call, "to", "name", %{"a" => data}}

      # Requests outside the callback contract get an error reply.
      unless is_map(data) do
        assert decode.(%{type: :host_call, reply_to: "to", name: "name", args: data}) ==
                 {:rejected_host_call, "to"}
      end

      unless is_binary(data) do
        assert decode.(%{type: :host_call, reply_to: "to", name: data, args: %{}}) ==
                 {:rejected_host_call, "to"}
      end

      assert decode.(%{type: :host_call, reply_to: "to", name: <<0xFF>>, args: %{}}) ==
               {:rejected_host_call, "to"}

      # A token too long to answer is an error, with no reply.
      long = :binary.copy("t", 257)
      assert {:error, _} = decode.(%{type: :host_call, reply_to: long, name: "name", args: %{}})
      assert {:error, _} = decode.(%{type: :host_call, reply_to: long})

      assert decode.(%{type: :host_call_cancel, reply_to: "to"}) == {:host_call_cancel, "to"}

      event = %{type: :kettlecorn, event: :proxy_reply, id: 1, result: data}
      assert decode.(%{type: :vm_message, data: event}) == {:message, event}
    end
  end

  test "boot events decode and unknown or incomplete events are ignored" do
    for event <- [:boot_ready, :boot_failed] do
      frame = <<3, :erlang.term_to_binary(%{type: :kettlecorn, event: event})::binary>>
      assert Protocol.decode(frame, 1024) == event
    end

    for event <- [
          %{event: :future_event},
          %{event: :proxy_reply, id: 1},
          %{event: :proxy_reply, result: {:ok, 1}},
          %{event: :late_load},
          %{event: :late_load, module: :not_a_binary}
        ] do
      frame = <<3, :erlang.term_to_binary(Map.put(event, :type, :kettlecorn))::binary>>
      assert Protocol.decode(frame, 1024) == :unknown
    end
  end

  property "late loads carry the module name as a binary" do
    check all(module <- binary()) do
      envelope = %{type: :kettlecorn, event: :late_load, module: module}
      frame = <<3, :erlang.term_to_binary(envelope)::binary>>
      assert Protocol.decode(frame, 1024 * 1024) == {:late_load, module}
    end
  end

  property "proxy replies preserve their id and result" do
    check all(id <- integer(0..0xFFFFFFFF), tag <- member_of([:ok, :error]), data <- plain_term()) do
      result = {tag, data}
      envelope = %{type: :kettlecorn, event: :proxy_reply, id: id, result: result}
      frame = <<3, :erlang.term_to_binary(envelope)::binary>>
      assert Protocol.decode(frame, 64 * 1024 * 1024) == {:proxy_reply, id, result}
    end
  end

  property "proxy timeout events only accept nonzero request IDs" do
    check all(id <- one_of([integer(1..0xFFFFFFFF), plain_term()])) do
      envelope = %{type: :kettlecorn, event: :proxy_timeout, id: id}
      frame = <<3, :erlang.term_to_binary(envelope)::binary>>
      expected = if id in 1..0xFFFFFFFF, do: {:proxy_timeout, id}, else: :unknown
      assert Protocol.decode(frame, 1024 * 1024) == expected
    end
  end

  property "malformed proxy results remain replies to the same call" do
    check all(
            id <- integer(0..0xFFFFFFFF),
            result <-
              filter(plain_term(), fn result ->
                not match?({tag, _} when tag in [:ok, :error], result)
              end)
          ) do
      envelope = %{type: :kettlecorn, event: :proxy_reply, id: id, result: result}
      frame = <<3, :erlang.term_to_binary(envelope)::binary>>

      assert Protocol.decode(frame, 64 * 1024 * 1024) ==
               {:proxy_reply, id, {:error, {:bad_reply, result}}}
    end
  end

  test "message decoding enforces the memory budget on compressed payloads" do
    envelope = %{type: :vm_message, data: :binary.copy("x", 4096)}
    frame = <<3, :erlang.term_to_binary(envelope, [:compressed])::binary>>
    assert byte_size(frame) < 1024
    assert Protocol.decode(frame, 1024) == {:error, :too_large}
    assert Protocol.decode(frame, 8192) == {:message, envelope.data}
  end

  property "anything else in a message frame is an error, never a raise" do
    check all(
            body <-
              one_of([
                binary(),
                map(plain_term(), &:erlang.term_to_binary/1),
                map(
                  filter(plain_term(), &(not is_binary(&1))),
                  &:erlang.term_to_binary(%{type: :host_call, reply_to: &1})
                ),
                map(
                  filter(plain_term(), &(not is_binary(&1))),
                  &:erlang.term_to_binary(%{type: :host_call_cancel, reply_to: &1})
                )
              ])
          ) do
      assert {:error, _} = Protocol.decode(<<3, body::binary>>, 64 * 1024 * 1024)
    end
  end

  property "frame decoding never raises or creates atoms" do
    check all(frame <- binary(), max_bytes <- integer(0..4096)) do
      before = :erlang.system_info(:atom_count)

      for bytes <- [frame, <<3, frame::binary>>] do
        result = Protocol.decode(bytes, max_bytes)
        assert is_tuple(result) or result in [:boot_ready, :boot_failed, :unknown]
      end

      assert :erlang.system_info(:atom_count) == before
    end
  end

  property "VM frames decode to their fields" do
    check all(
            data <- binary(),
            id <- integer(0..0xFFFFFFFF),
            status <- integer(0..4)
          ) do
      assert Protocol.decode(<<1, data::binary>>, 1024) == {:stdout, data}
      assert Protocol.decode(<<2, data::binary>>, 1024) == {:stderr, data}
      assert Protocol.decode(<<4, data::binary>>, 1024) == {:fatal, data}
      assert {:send_result, ^id, _} = Protocol.decode(<<5, id::32, status>>, 1024)
    end
  end

  property "call frames preserve their fields" do
    check all(
            timeout <- one_of([integer(0..1_000_000), constant(:infinity)]),
            id <- integer(0..0xFFFFFFFF),
            target <- binary(),
            request <- plain_term()
          ) do
      prepared = Protocol.call_frame!(target, request, timeout)
      frame = Protocol.send_frame(id, prepared) |> IO.iodata_to_binary()

      assert <<16, ^id::32, 2, size::32, proxy::binary-size(size), payload::binary>> = frame
      assert proxy == "kettlecorn_proxy"

      assert ETF.decode(payload) ==
               {:ok,
                %{
                  "kind" => "call",
                  "target" => target,
                  "request" => request,
                  "proxy_timeout_ms" => timeout
                }}
    end
  end

  defmodule Fields do
    @moduledoc false
    defstruct [:value]
  end

  # A plain struct has no Enumerable implementation, and enumerating a range or
  # a stream shows other values than the fields ETF encodes.
  property "payloads and host-call replies keep structs, and refuse functions anywhere" do
    check all(data <- plain_term()) do
      fun = fn value -> value end
      payload = [%Fields{value: data}, MapSet.new([data]), 1..(2 ** 40)]

      {_kind, _name, etf} = Protocol.message_frame!("echo", payload)
      assert :erlang.binary_to_term(etf) == payload

      {_kind, _name, etf} = Protocol.cast_frame!("echo", payload)

      assert :erlang.binary_to_term(etf) == %{
               "kind" => "cast",
               "target" => "echo",
               "request" => payload
             }

      {_kind, _name, etf} = HostCalls.prepare("reply", {:ok, payload}, nil)
      assert :erlang.binary_to_term(etf) == {:ok, payload}

      for nested <- [
            %Fields{value: [data, fun]},
            %{fun => data},
            {data, %{data => [fun]}},
            Stream.map([data], fun)
          ] do
        assert_raise ArgumentError, ~r/functions/, fn ->
          Protocol.message_frame!("echo", [data, nested])
        end
      end
    end
  end

  property "frames split back into their bodies, however the bytes arrive" do
    check all(
            bodies <- list_of(binary(), max_length: 5),
            cuts <- list_of(integer(0..32), max_length: 30)
          ) do
      stream = bodies |> Enum.map(&Protocol.frame([&1])) |> IO.iodata_to_binary()

      {head, decoder, rest} =
        Enum.reduce(cuts, {[], {:header, ""}, stream}, fn cut, {bodies, decoder, bytes} ->
          cut = min(cut, byte_size(bytes))
          <<record::binary-size(^cut), rest::binary>> = bytes
          assert {:ok, complete, decoder} = Protocol.split(record, 1_000_000, decoder)
          {bodies ++ complete, decoder, rest}
        end)

      assert {:ok, tail, {:header, ""}} = Protocol.split(rest, 1_000_000, decoder)
      assert head ++ tail == bodies
    end
  end

  property "incremental frame splitting never raises or creates atoms, and enforces the limit" do
    check all(records <- list_of(binary(), max_length: 10), max <- integer(0..64)) do
      before = :erlang.system_info(:atom_count)

      result =
        Enum.reduce_while(records, {:ok, [], {:header, ""}}, fn record, {:ok, bodies, decoder} ->
          case Protocol.split(record, max, decoder) do
            {:ok, complete, decoder} -> {:cont, {:ok, bodies ++ complete, decoder}}
            {:error, _reason} = error -> {:halt, error}
          end
        end)

      assert :erlang.system_info(:atom_count) == before

      case result do
        {:ok, bodies, _decoder} ->
          assert Enum.all?(bodies, &(is_binary(&1) and byte_size(&1) <= max))

        {:error, {:frame_too_large, length}} ->
          assert length > max
      end
    end
  end

  # Launcher reports carry guest names and compiler output; shaped like real
  # reports, with any value in any field.
  defp report_json do
    keys =
      ~w(outcome digest diagnostics calls application modules module imports funs instructions) ++
        ~w(function arity lines name severity file line column message lock resource status kind) ++
        ~w(applications optional_applications included_applications start_phases start_module)

    leaf =
      one_of([
        integer(),
        string(:printable),
        member_of(
          ~w(compiled locked failed composed inspected error warning) ++
            [nil, true]
        )
      ])

    tree(leaf, fn child ->
      one_of([
        list_of(child, max_length: 4),
        map_of(one_of([member_of(keys), string(:printable)]), child, max_length: 6)
      ])
    end)
    |> map(&JSON.encode!/1)
  end

  defp launcher_error_json do
    map(
      fixed_map(%{"outcome" => constant("error"), "message" => plain_term_for_json()}),
      &JSON.encode!/1
    )
  end

  defp plain_term_for_json, do: one_of([string(:printable), integer(), constant(nil)])

  property "launcher reports never raise or create atoms" do
    check all(
            output <- one_of([report_json(), launcher_error_json(), binary()]),
            decode <-
              member_of([
                &Report.compiled/1,
                &Report.locked/1,
                &Report.composed/1,
                &Report.inspected/1
              ]),
            status <- member_of([0, 1, 2]),
            max_runs: 500
          ) do
      before = :erlang.system_info(:atom_count)

      assert_result(Runtime.Report.decode(output, status, decode))

      assert :erlang.system_info(:atom_count) == before
    end
  end

  # The excerpt stops at 200 bytes, here inside the "é".
  test "unexpected launcher output appears in errors as valid UTF-8" do
    for output <- [<<0xFF, 0xFE, "not json">>, String.duplicate("a", 199) <> "é"] do
      assert {:error, "unexpected launcher output: " <> excerpt} =
               Runtime.Report.decode(output, 0, &Report.compiled/1)

      assert String.valid?(excerpt)
    end
  end

  test "a compilation accepts only a compilation report" do
    assert {:error, "unexpected launcher output: " <> _} =
             Runtime.Report.decode(
               ~s({"outcome":"inspected","calls":[]}),
               0,
               &Report.compiled/1
             )
  end

  test "launcher reload rejections use the guest's reason and details" do
    for {reason, details, expected} <- [
          {"incompatible_bundle", [], :incompatible_bundle},
          {"protected_application", ["stdlib"], {:protected_application, ["stdlib"]}},
          {"module_conflict", ["Elixir.String"], {:module_conflict, ["Elixir.String"]}}
        ] do
      report = JSON.encode!(%{outcome: "reload_rejected", reason: reason, details: details})
      assert Runtime.Report.decode(report, 0, &Reply.report/1) == {:error, expected}
    end
  end

  @named_reload_reasons ~w(old_code_in_use invalid_modules module_conflict protected_application not_loaded
    not_resumed no_process not_suspended code_change_failed)a

  property "reload replies decode valid results and failures without creating atoms" do
    names = list_of(string(:printable), max_length: 4)

    check all(
            loaded <- names,
            removed <- names,
            migrated <- names,
            unchanged <- non_negative_integer(),
            message <- string(:printable)
          ) do
      before = :erlang.system_info(:atom_count)
      summary = %{loaded: loaded, removed: removed, migrated: migrated, unchanged: unchanged}
      wire = Map.new(summary, fn {key, value} -> {Atom.to_string(key), value} end)
      assert Reply.decode({:ok, {:ok, wire}}) == {:ok, summary}

      for reason <- @named_reload_reasons do
        wire = %{"reason" => Atom.to_string(reason), "details" => loaded}
        assert Reply.decode({:ok, {:error, wire}}) == {:error, {reason, loaded}}
      end

      for reason <- [:incompatible_bundle, :invalid_request] do
        wire = %{"reason" => Atom.to_string(reason), "details" => []}
        assert Reply.decode({:ok, {:error, wire}}) == {:error, reason}
      end

      wire = %{"reason" => "not_written", "message" => message}
      assert Reply.decode({:ok, {:error, wire}}) == {:error, {:not_written, message}}
      assert :erlang.system_info(:atom_count) == before
    end
  end

  property "reload replies never raise or create atoms on arbitrary fields" do
    known =
      Enum.map(
        @named_reload_reasons ++ [:not_written, :invalid_request, :incompatible_bundle],
        &Atom.to_string/1
      )

    check all(
            reason <- one_of([string(:printable), member_of(known)]),
            body <- optional_map(%{"details" => plain_term(), "message" => plain_term()}),
            success <-
              fixed_map(Map.new(~w(loaded removed unchanged migrated), &{&1, plain_term()})),
            payload <- plain_term()
          ) do
      before = :erlang.system_info(:atom_count)
      assert_result(Reply.decode({:ok, {:error, Map.put(body, "reason", reason)}}))
      assert_result(Reply.decode({:ok, {:ok, success}}))
      assert_result(Reply.decode({:ok, payload}))
      assert :erlang.system_info(:atom_count) == before
    end
  end

  defp assert_result(result) do
    assert match?({:ok, _}, result) or match?({:error, _}, result)
  end
end
