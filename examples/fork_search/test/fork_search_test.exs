defmodule ForkSearchTest do
  use ExUnit.Case, async: false

  alias ForkSearch.{Bank, Checkpoint, Cluster, Failure, Generations, Guest, Search, Shrink}

  setup_all do
    runtime = System.fetch_env!("KETTLECORN_RUNTIME")
    out = Path.join(System.tmp_dir!(), "fork-search-test-#{System.unique_integer([:positive])}")
    File.mkdir_p!(out)
    on_exit(fn -> File.rm_rf!(out) end)

    {:ok, pool} = Generations.start_link()
    Process.unlink(pool)

    guest = Path.join(out, "guest")

    %{
      out: out,
      pool: pool,
      bank: %{runtime: runtime, app: Guest.compile(:bank, runtime, guest), balance: 100},
      cluster: %{
        runtime: runtime,
        app: Guest.compile(:replicated_bank, runtime, guest),
        accounts: 10
      }
    }
  end

  # Runs `before` and saves a checkpoint, then restores it once per entry in
  # `afters`, runs that entry's commands, and returns each check result.
  defp forks(system, config, ctx, before, afters) do
    dir = Path.join(ctx.out, "#{System.unique_integer([:positive])}")
    File.mkdir_p!(dir)
    instance = system.boot(config)

    checkpoint =
      try do
        Enum.each(before, &(:ok = system.run(instance, &1)))
        system.capture(instance, dir)
      after
        system.stop(instance)
      end

    for commands <- afters do
      fork = system.restore(config, checkpoint, ctx.pool)

      try do
        Enum.each(commands, &(:ok = system.run(fork, &1)))
        system.check(fork)
      after
        system.stop(fork)
      end
    end
  end

  # Account 2 is suspended with a 10-unit credit in its mailbox.
  @queued_credit [{"suspend", 2}, {"transfer", 900_001, 1, 2, 10}, {"wait", 50}]

  test "the CLI rejects unknown commands and options, unknown modes, and counts below 1" do
    alias ForkSearch.CLI

    assert {:ok, :bank, [mode: "fixed", steps: 2]} = CLI.parse(~w(bank --mode fixed --steps 2))
    assert {:ok, {:repro, "dir"}, []} = CLI.parse(~w(repro dir))
    assert :help = CLI.parse(~w(--help))
    assert :help = CLI.parse(~w(-h))
    assert {:error, "expected bank, cluster, or repro FAILURE_DIR"} = CLI.parse([])
    assert {:error, "expected bank, cluster, or repro FAILURE_DIR"} = CLI.parse(~w(bnak))
    assert {:error, "expected bank, cluster, or repro FAILURE_DIR"} = CLI.parse(~w(repro))
    assert {:error, "unknown option --mod"} = CLI.parse(~w(bank --mod fixed))
    assert {:error, "invalid value \"two\" for --steps"} = CLI.parse(~w(bank --steps two))
    assert {:error, "--mode must be bug or fixed, not \"fixd\""} = CLI.parse(~w(bank --mode fixd))
    assert {:error, "--steps must be at least 1"} = CLI.parse(~w(bank --steps 0))
    assert {:error, "--workers must be at least 1"} = CLI.parse(~w(cluster --workers -1))
  end

  test "a bank fork loses a cast credit only if the account dies with it queued", ctx do
    config = Map.merge(ctx.bank, %{mode: "cast", accounts: 20})

    assert [[], [kill]] =
             forks(Bank, config, ctx, @queued_credit, [[{"resume", 2}], [{"kill", 2}]])

    assert kill =~ "money is not conserved"
  end

  test "the fixed bank keeps the credit when the account dies", ctx do
    config = Map.merge(ctx.bank, %{mode: "call", accounts: 20})
    assert [[]] = forks(Bank, config, ctx, @queued_credit, [[{"kill", 2}]])
  end

  # The primary, a, has replication messages for transfer 900_001 queued.
  @failover [{"partition", "a"}, "failover"]

  test "a cluster checkpoint holds queued replication messages", ctx do
    config = Map.put(ctx.cluster, :fixed, false)
    transfer = [{"transfer", 900_001, 1, 2, 10}]

    assert [[lost], []] =
             forks(Cluster, config, ctx, transfer, [@failover, [{"deliver", 100} | @failover]])

    assert lost =~ "acknowledged transfers lost: [900001]"
  end

  test "the fixed cluster acknowledges only replicated transfers", ctx do
    config = Map.put(ctx.cluster, :fixed, true)
    assert [[]] = forks(Cluster, config, ctx, [{"transfer", 900_001, 1, 2, 10}], [@failover])
  end

  test "a parallel save preserves the router-idle state while the source continues", ctx do
    config = Map.put(ctx.cluster, :fixed, false)
    source = Cluster.boot(config)

    try do
      :ok = Cluster.run(source, {"transfer", 900_001, 1, 2, 10})
      before = Cluster.observe(source)
      assert before.queued == 2
      checkpoint = Cluster.capture(source, Path.join(ctx.out, "parallel-cut"))
      :ok = Cluster.run(source, {"deliver", 100})
      assert Cluster.observe(source).queued == 0

      dir = Failure.save(Path.join(ctx.out, "cluster-failure"), Cluster, checkpoint, [], ctx.pool)
      :ok = Checkpoint.discard(checkpoint)
      refute File.exists?(checkpoint.dir)
      saved = Failure.load(move_bundle(dir))
      copy = Cluster.restore(config, saved.checkpoint, ctx.pool)

      try do
        assert Cluster.observe(copy) == before
      after
        Cluster.stop(copy)
      end
    after
      Cluster.stop(source)
    end
  end

  test "cluster capture removes the checkpoint directory when draining sees a stopped node",
       ctx do
    instance = Cluster.boot(Map.put(ctx.cluster, :fixed, false))
    router = instance.router
    vm = :sys.get_state(router).vms["a"]
    dir = Path.join(ctx.out, "failed-cluster-cut")

    :ok = :sys.suspend(router)
    request = :gen_server.send_request(router, {:capture, dir})
    send(router, {:kettlecorn, vm, {:stopped, %{}}})
    :ok = :sys.resume(router)

    assert {:error, {{:node_stopped, ^vm, %{}}, ^router}} =
             :gen_server.wait_response(request, 120_000)

    assert File.ls!(dir) == []
  end

  test "replays reserve distinct generations from the saved watermark", ctx do
    dir = Path.join(ctx.out, "replay-pool")
    {:ok, first} = Generations.start_replay(dir, 41)
    {:ok, second} = Generations.start_replay(dir, 41)
    assert Generations.next(first) == 41
    assert Generations.next(second) == 42

    Agent.stop(first)
    Agent.stop(second)
    File.touch!(Path.join([dir, "replay-generations", "README"]))
    {:ok, later} = Generations.start_replay(dir, 41)
    assert Generations.next(later) == 43
  end

  test "the search finds a lost credit that replays after moving the saved failure", ctx do
    config = Map.merge(ctx.bank, %{mode: "cast", accounts: 1000})

    result =
      Search.run(Bank, config,
        dir: Path.join(ctx.out, "search"),
        pool: ctx.pool,
        log: fn _ -> :ok end
      )

    assert %{status: :failed, failure: failure} = result
    assert Enum.any?(failure.violations, &(&1 =~ "money is not conserved"))

    shrunk = Shrink.run(Bank, config, ctx.pool, failure, log: fn _ -> :ok end, runs: 3)
    assert {failed, 3} = shrunk.reproduced
    assert failed > 0

    dir =
      Failure.save(
        Path.join(ctx.out, "failure"),
        Bank,
        failure.checkpoint,
        shrunk.commands,
        ctx.pool
      )

    metadata = Path.join(dir, "failure.etf")
    data = metadata |> File.read!() |> :erlang.binary_to_term([:safe])
    assert [%{file: "bank.kc"}] = data.checkpoint.archives

    dir = move_bundle(dir)
    saved = Failure.load(dir)
    assert saved.next_generation == Generations.watermark(ctx.pool)
    {:ok, replay} = Generations.start_replay(dir, saved.next_generation)
    assert Shrink.replay(Bank, config, replay, saved.checkpoint, saved.commands) != []
  end

  defmodule SlowFork do
    @moduledoc false
    # Fork 1 never finishes its command; fork 2 reports a violation.
    alias ForkSearch.Checkpoint

    def search_limits, do: %{max_checkpoints: 2, ids_per_command: 1}
    def boot(_config), do: %{}
    def restore(_config, _checkpoint, _pool), do: %{}
    def capture(_instance, dir), do: %Checkpoint{dir: Path.join(dir, "root")}
    def observe(_instance), do: %{}
    def signature(_observation), do: :same
    def next_command(_observation, rng, ctx), do: {ctx.next_id, rng, ctx}
    def run(_instance, 10_000), do: Process.sleep(:infinity)

    def run(_instance, command) do
      Process.put(:command, command)
      :ok
    end

    def check(_instance), do: if(Process.get(:command) == 20_000, do: ["found"], else: [])
    def stop(_instance), do: :ok
  end

  test "a timed-out fork counts as a crash without hiding another fork's violation", ctx do
    result =
      Search.run(__MODULE__.SlowFork, %{},
        dir: Path.join(ctx.out, "slow-fork"),
        pool: ctx.pool,
        steps: 1,
        corpus: false,
        fork_timeout: 1_000,
        log: fn _ -> :ok end
      )

    assert %{status: :failed, failure: %{violations: ["found"]}, stats: %{crashes: 1}} = result
  end

  defp move_bundle(dir) do
    moved = dir <> "-moved"
    File.rename!(dir, moved)
    moved
  end
end
