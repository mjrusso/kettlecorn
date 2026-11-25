defmodule Kettlecorn.RunTaskTest do
  use ExUnit.Case, async: true

  @moduletag :tmp_dir

  test "a missing runtime explains how to install it", %{tmp_dir: dir} do
    {output, status} = run_task(["-e", "1"], dir, nil)

    assert status == 1

    assert output =~
             "No Kettlecorn runtime found: run `mix kettlecorn.install`, " <>
               "or set :runtime / KETTLECORN_RUNTIME"
  end

  @tag :integration
  test "help and invalid options are handled by the CLI", %{tmp_dir: dir} do
    assert {help, 0} = run_task(["--iex", "--help"], dir)
    assert help =~ "kettlecorn-run [options]"

    assert {error, 64} = run_task(["--iex", "--unknown-option"], dir)
    assert error =~ "unknown option --unknown-option"
  end

  @tag :integration
  test "HTTP requests without grants explain how to enable access", %{tmp_dir: dir} do
    assert {output, 1} =
             run_task(["-e", ~s|Req.get!("https://example.test/")|], dir)

    assert output =~ "Kettlecorn.NetworkDisabledError"
    assert output =~ "--http"
  end

  # CLI scripts start without the evaluator's budget.
  describe "guest budgets" do
    @describetag :integration

    test "stop a worker that exceeds its limit", %{tmp_dir: dir} do
      code = ~S"""
      alias Kettlecorn.Budget

      limit = 100_000
      budget = Budget.new(limit)

      {worker, monitor} =
        spawn_monitor(fn ->
          :ok = Budget.attach(budget)
          Stream.repeatedly(fn -> :x end) |> Stream.run()
        end)

      receive do
        {:DOWN, ^monitor, :process, ^worker, :killed} -> :ok
      end

      {used, true} = Budget.close(budget)
      true = used > limit
      """

      assert {_, 0} = run_task(["--timeout", "30s", "-e", code], dir)
    end

    test "stop both processes when a descendant exceeds the limit", %{tmp_dir: dir} do
      code = ~S"""
      alias Kettlecorn.Budget

      limit = 100_000
      budget = Budget.new(limit)
      parent = self()

      {worker, worker_monitor} =
        spawn_monitor(fn ->
          :ok = Budget.attach(budget)

          child =
            spawn(fn ->
              receive do
                :go -> Stream.repeatedly(fn -> :x end) |> Stream.run()
              end
            end)

          send(parent, {:child, child})
          Process.sleep(:infinity)
        end)

      child = receive do: ({:child, pid} -> pid)
      child_monitor = Process.monitor(child)
      send(child, :go)

      receive do
        {:DOWN, ^worker_monitor, :process, ^worker, :killed} -> :ok
      end

      receive do
        {:DOWN, ^child_monitor, :process, ^child, :killed} -> :ok
      end

      {used, true} = Budget.close(budget)
      true = used > limit
      """

      assert {_, 0} = run_task(["--timeout", "30s", "-e", code], dir)
    end

    test "exclude existing servers and reject reattachment", %{tmp_dir: dir} do
      code = ~S"""
      alias Kettlecorn.Budget

      {:ok, server} = Agent.start_link(fn -> nil end)
      {:reductions, before} = Process.info(server, :reductions)
      limit = 100_000
      budget = Budget.new(limit)
      other = Budget.new(:infinity)
      parent = self()

      {worker, monitor} =
        spawn_monitor(fn ->
          :ok = Budget.attach(budget)
          {:error, :attached} = Budget.attach(other)

          result = Agent.get(server, fn _ -> Enum.reduce(1..300_000, 0, &+/2) end)
          send(parent, {:result, result})

          receive do
            :closed -> {:error, :attached} = Budget.attach(other)
          end
        end)

      receive do
        {:result, 45_000_150_000} -> :ok
      end

      {:reductions, after_call} = Process.info(server, :reductions)
      true = after_call - before > limit
      {used, false} = Budget.close(budget)
      true = used in 1..limit
      send(worker, :closed)

      receive do
        {:DOWN, ^monitor, :process, ^worker, :normal} -> :ok
      end
      """

      assert {_, 0} = run_task(["--timeout", "30s", "-e", code], dir)
    end
  end

  @tag :integration
  test "an explicit runtime can have a symlinked parent directory", %{tmp_dir: dir} do
    parent = Path.join(dir, "real")
    TestRuntime.fixture(Path.join(parent, "runtime"))
    alias_dir = Path.join(dir, "alias")
    File.ln_s!(parent, alias_dir)

    assert {output, 0} =
             run_task(["--runtime", Path.join(alias_dir, "runtime"), "--iex"], dir, nil)

    assert output =~ "Run this command in your terminal to start IEx:"
  end

  @tag :integration
  test "scripts and expressions preserve guest arguments", %{tmp_dir: dir} do
    script = Path.join(dir, "script with spaces.exs")
    File.write!(script, "IO.inspect(System.argv())")
    args = ["a b", "--runtime", "not-a-runtime", "--iex", "$(echo unsafe)"]

    assert {output, 0} = run_task([script | args], dir)
    assert output =~ inspect(args)

    assert {output, 0} =
             run_task(["-e", "IO.inspect(System.argv())", "--" | args], dir)

    assert output =~ inspect(args)
  end

  @tag :integration
  test "an explicit runtime overrides discovery and preserves the exit status", %{tmp_dir: dir} do
    assert {output, 23} =
             run_task(
               [
                 "--runtime",
                 TestRuntime.runtime(),
                 "--timeout",
                 "30s",
                 "-e",
                 ~s|IO.puts(:stderr, "diagnostic"); System.halt(23)|
               ],
               dir,
               nil
             )

    assert output =~ "diagnostic\n"
  end

  @tag :integration
  test "scripts can read piped input", %{tmp_dir: dir} do
    input_file = Path.join(dir, "stdin")
    File.write!(input_file, "piped input\n")

    assert {output, 0} =
             with_stdin(
               ~S|exec mix kettlecorn.run -e 'IO.write(IO.gets(""))'|,
               input_file,
               task_options(dir, TestRuntime.runtime())
             )

    assert output =~ "piped input\n"
  end

  @tag :integration
  test "IEx prints a runnable command bound to the resolved runtime", %{tmp_dir: dir} do
    runtime_link = Path.join(dir, "selected-runtime")
    File.ln_s!(TestRuntime.runtime(), runtime_link)
    input_file = Path.join(dir, "stdin")
    File.write!(input_file, "IO.puts(:interactive)\n")

    assert {command, 0} =
             System.cmd(
               "mix",
               ["kettlecorn.run", "--runtime", runtime_link, "--iex", "-e", "IO.puts(:loaded)"],
               Keyword.delete(task_options(dir, TestRuntime.runtime()), :stderr_to_stdout)
             )

    refute command =~ "Interactive Elixir"
    File.rm!(runtime_link)

    assert {result, 0} =
             with_stdin(
               String.trim(command),
               input_file,
               task_options(dir, Path.join(dir, "missing-runtime"))
             )

    assert result =~ "Interactive Elixir"
    assert result =~ "loaded\n"
    assert result =~ "interactive\n"
  end

  @tag :integration
  test "IEx handoff preserves HTTP and network grants", %{tmp_dir: dir} do
    {:ok, listener} = :gen_tcp.listen(0, ip: {127, 0, 0, 1}, active: false)
    {:ok, port} = :inet.port(listener)
    input_file = Path.join(dir, "stdin")
    File.write!(input_file, ":ok\n")

    code = """
    true = Kettlecorn.HTTP.available?()
    {:ok, socket} = :gen_tcp.connect({127, 0, 0, 1}, #{port}, [], 2_000)
    :gen_tcp.close(socket)
    IO.puts(:grants_enabled)
    """

    assert {command, 0} =
             System.cmd(
               "mix",
               ["kettlecorn.run", "--http", "--network", "--iex", "-e", code],
               Keyword.delete(task_options(dir, TestRuntime.runtime()), :stderr_to_stdout)
             )

    assert {output, 0} =
             with_stdin(
               String.trim(command),
               input_file,
               task_options(dir, TestRuntime.runtime())
             )

    assert output =~ "grants_enabled\n"
  end

  @tag :integration
  @tag timeout: 120_000
  test "exiting the host Mix process stops the CLI and removes its root", %{tmp_dir: dir} do
    instances = Path.join(dir, "instances")
    File.mkdir_p!(instances)

    options = task_options(dir, TestRuntime.runtime())

    environment =
      for {name, value} <- [{"TMPDIR", instances} | options[:env]],
          do: {String.to_charlist(name), String.to_charlist(value)}

    port =
      Port.open({:spawn_executable, System.find_executable("mix")}, [
        :binary,
        :exit_status,
        :eof,
        :stderr_to_stdout,
        args: [
          "kettlecorn.run",
          "--timeout",
          "120s",
          "-e",
          ~s|IO.puts("ready"); Process.sleep(:infinity)|
        ],
        cd: options[:cd],
        env: environment
      ])

    {:os_pid, pid} = Port.info(port, :os_pid)

    on_exit(fn ->
      if Port.info(port),
        do: System.cmd("kill", ["-TERM", to_string(pid)], stderr_to_stdout: true)
    end)

    deadline = System.monotonic_time(:millisecond) + 90_000
    await_ready(port, "", deadline)
    assert Path.wildcard(Path.join(instances, "kettlecorn-run.*")) != []
    assert {_, 0} = System.cmd("kill", ["-TERM", to_string(pid)])
    assert_receive {^port, {:exit_status, _status}}, 10_000
    assert_receive {^port, :eof}, 5_000
    assert Path.wildcard(Path.join(instances, "kettlecorn-run.*")) == []
    Port.close(port)
  end

  defp await_ready(port, output, deadline) do
    unless output =~ "ready\n" do
      remaining = max(deadline - System.monotonic_time(:millisecond), 0)

      receive do
        {^port, {:data, chunk}} ->
          await_ready(port, output <> chunk, deadline)

        {^port, event} ->
          flunk("CLI stopped before reporting ready (#{inspect(event)})\n#{output}")
      after
        remaining ->
          flunk("Timed out waiting for CLI readiness\n#{output}")
      end
    end
  end

  @tag :integration
  test "the HTTP grant sends requests through the proxy in the launcher's environment",
       %{tmp_dir: dir} do
    proxy = TestProxy.start()
    url = "http://user:secret@127.0.0.1:#{proxy}"

    env =
      for name <- ~w(http_proxy https_proxy HTTP_PROXY HTTPS_PROXY), do: {name, url}

    env = env ++ [{"no_proxy", nil}, {"NO_PROXY", nil}]

    code = ~S"""
    IO.inspect({Kettlecorn.HTTP.request(:get, "http://kettlecorn.test/hello"),
                Kettlecorn.HTTP.request(:get, "https://kettlecorn.test/")})
    """

    {output, 0} =
      System.cmd(
        "mix",
        ["kettlecorn.run", "--http", "-e", code],
        Keyword.update!(task_options(dir, TestRuntime.runtime()), :env, &(&1 ++ env))
      )

    assert output =~ ~s|{{:ok, %{status: 200|
    assert output =~ ~s|body: "proxied"|

    # Plain HTTP goes to the proxy with the absolute URL. HTTPS opens a
    # tunnel, and TLS for the origin starts inside it.
    assert_received {:proxy, "GET http://kettlecorn.test/hello HTTP/1.1" <> head}
    assert head =~ ~r/proxy-authorization: Basic dXNlcjpzZWNyZXQ=/i
    assert_received {:proxy, "CONNECT kettlecorn.test:443 HTTP/1.1" <> head}
    assert head =~ ~r/proxy-authorization: Basic dXNlcjpzZWNyZXQ=/i
    # A TLS handshake record whose client hello names the origin.
    assert_received {:tunnel, <<0x16, _::binary>> = hello}
    assert hello =~ "kettlecorn.test"
  end

  defp run_task(args, dir, runtime \\ TestRuntime.runtime()) do
    System.cmd("mix", ["kettlecorn.run" | args], task_options(dir, runtime))
  end

  defp with_stdin(command, input, options) do
    System.cmd("sh", ["-c", command <> ~s| < "$0"|, input], options)
  end

  defp task_options(dir, runtime) do
    [
      cd: Path.expand("..", __DIR__),
      stderr_to_stdout: true,
      env: [
        {"MIX_ENV", "test"},
        {"KETTLECORN_RUNTIME", runtime},
        {"XDG_CACHE_HOME", Path.join(dir, "cache")},
        {"ERL_FLAGS", "+S 2:2"}
      ]
    ]
  end
end
