# Run with `just bench-workloads`; BENCH_TIME sets seconds per scenario.
# Guest timings include round trips to a running VM. Evaluated programs
# use erl_eval on both sides; compiled programs use the guest interpreter
# and the host JIT. See host/guides/performance.md for the methodology.

time = String.to_integer(System.get_env("BENCH_TIME", "5"))

# The VM's messages go to its owner, but Benchee runs each scenario in a
# process of its own: the owner forwards them to the process that asked last.
forwarder =
  spawn_link(fn ->
    loop = fn loop, to ->
      receive do
        {:reply_to, pid} ->
          loop.(loop, pid)

        {:kettlecorn, vm, _event} = message ->
          if to, do: send(to, message)
          Kettlecorn.acknowledge(vm)
          loop.(loop, to)
      end
    end

    loop.(loop, nil)
  end)

modules =
  File.read!(Path.join(__DIR__, "programs.exs")) <>
    ~S"""
    defmodule Bench.Counter do
      use GenServer
      def init(n), do: {:ok, n}
      def handle_call(:incr, _from, n), do: {:reply, n + 1, n + 1}
    end

    defmodule Bench.Runner do
      use GenServer
      def init(nil), do: {:ok, nil}
      def handle_call({:run, program}, _from, nil), do: {:reply, Bench.Programs.run(program), nil}
    end
    """

Code.compile_string(modules)
{:ok, _} = GenServer.start(Bench.Counter, 0, name: :bench_counter)

{:ok, vm} =
  Kettlecorn.start_link(runtime: System.fetch_env!("KETTLECORN_RUNTIME"), owner: forwarder)

{:ok, _} =
  Kettlecorn.eval(
    vm,
    modules <>
      ~S"""
      {:ok, _} = GenServer.start(Bench.Counter, 0, name: :bench_counter)
      {:ok, _} = GenServer.start(Bench.Runner, nil, name: :bench_runner)

      echo = spawn(fn ->
        loop = fn loop ->
          receive do
            {:wasm, payload} -> Kettlecorn.Host.send({:echo, payload}); loop.(loop)
          end
        end
        loop.(loop)
      end)

      Process.register(echo, :bench_echo)
      """,
    timeout: 60_000
  )

Benchee.run(
  %{
    "eval \"1 + 1\"" => fn -> {:ok, %{"value" => 2}} = Kettlecorn.eval(vm, "1 + 1") end,
    "call a guest GenServer" => fn -> {:ok, _} = Kettlecorn.call(vm, :bench_counter, :incr) end,
    "message to a guest process and back" =>
      {fn ->
         :ok = Kettlecorn.send(vm, :bench_echo, :ping)

         receive do
           {:kettlecorn, ^vm, {:message, {:echo, :ping}}} -> :ok
         end
       end,
       before_each: fn input ->
         send(forwarder, {:reply_to, self()})
         input
       end},
    "native: call a GenServer on the host" => fn -> GenServer.call(:bench_counter, :incr) end
  },
  title: "Round trips",
  warmup: 1,
  time: time,
  memory_time: 0
)

for {name, program} <- Enum.sort(Bench.Programs.workloads()) do
  code = Bench.Programs.source(program)

  Benchee.run(
    %{
      "guest" => fn -> {:ok, _} = Kettlecorn.eval(vm, code, timeout: 60_000) end,
      "native" => fn -> Code.eval_string(code) end
    },
    title: "#{name}, evaluated",
    warmup: 1,
    time: time,
    memory_time: 0,
    print: [configuration: false, benchmarking: false]
  )
end

for {name, program} <- Enum.sort(Bench.Programs.workloads()) do
  Benchee.run(
    %{
      "guest" => fn -> {:ok, _} = Kettlecorn.call(vm, :bench_runner, {:run, program}, 60_000) end,
      "native" => fn -> Bench.Programs.run(program) end
    },
    title: "#{name}, compiled",
    warmup: 1,
    time: time,
    memory_time: 0,
    print: [configuration: false, benchmarking: false]
  )
end

Kettlecorn.stop(vm)
