work = System.fetch_env!("KETTLECORN_BENCH_WORK")
runtime = System.fetch_env!("KETTLECORN_RUNTIME")

%{"otp" => otp, "elixir" => elixir} =
  runtime |> Path.join("manifest.json") |> File.read!() |> JSON.decode!()

root = to_string(:code.root_dir())
release = to_string(:erlang.system_info(:otp_release))

host_otp =
  [root, "releases", release, "OTP_VERSION"] |> Path.join() |> File.read!() |> String.trim()

unless host_otp == otp and System.version() == elixir do
  raise "the host toolchain must match OTP #{otp} and Elixir #{elixir}"
end

loader =
  for path <- ["../programs.exs", "sample.exs"],
      {module, beam} <- Code.compile_file(path, __DIR__) do
    name = inspect(module)

    """
    {:module, #{name}} =
      :code.load_binary(#{name}, ~c"#{module}.beam", Base.decode64!("#{Base.encode64(beam)}"))
    """
  end

File.write!(Path.join(work, "workloads.exs"), [
  loader,
  """
  [count, fixture] = System.argv()
  Bench.Sample.run(String.to_integer(count), fixture)
  """
])
