# Run with `just bench-checkpoints`; BENCH_TIME sets seconds per scenario.
# Saves, pauses, and resumes checkpoints of a running VM, then saves and
# restores a boot checkpoint with bin/kettlecorn-run. See host/guides/performance.md.

Code.require_file("checkpoint_bench.exs", __DIR__)

time = String.to_integer(System.get_env("BENCH_TIME", "10"))
runtime = System.fetch_env!("KETTLECORN_RUNTIME")
max_memory = 128 * 1024 * 1024

:ok =
  Kettlecorn.Dir.with_temp(fn dir ->
    archive = Path.join(dir, "capture.kc")

    {:ok, vm} =
      Kettlecorn.start(
        runtime: runtime,
        max_memory: max_memory,
        checkpointable: true,
        cache_dir: Path.join(dir, "live-cache"),
        stop_with: self()
      )

    save = fn -> Kettlecorn.save_checkpoint(vm, archive) end
    pause = fn -> Kettlecorn.pause_and_save_checkpoint(vm, archive) end

    try do
      :ok = CheckpointBench.seed!(vm)
      {:ok, <<_::256>>} = save.()
      IO.puts("Live checkpoint archive: #{File.stat!(archive).size} bytes")
      File.rm!(archive)

      CheckpointBench.run(
        %{
          "save_checkpoint" =>
            {save,
             after_each: fn {:ok, <<_::256>>} ->
               File.rm!(archive)
             end},
          "pause_and_save_checkpoint" =>
            {pause,
             after_each: fn {:ok, <<_::256>>, handle} ->
               :ok = Kettlecorn.resume_checkpoint(handle)
               File.rm!(archive)
             end},
          "resume_checkpoint" =>
            {&Kettlecorn.resume_checkpoint/1,
             before_each: fn _ ->
               {:ok, <<_::256>>, handle} = pause.()
               handle
             end,
             after_each: fn :ok -> File.rm!(archive) end}
        },
        time
      )

      :ok = CheckpointBench.verify!(vm)
    after
      Kettlecorn.stop(vm)
    end

    source = ~S"""
    defmodule CheckpointBenchApp do
      use Application

      def start(_type, _args) do
        :persistent_term.put(:checkpoint_bench, 42)
        File.write!("/tmp/checkpoint-bench", "saved")

        {:ok,
         spawn_link(fn ->
           "verify\n" = IO.gets("")
           42 = :persistent_term.get(:checkpoint_bench)
           "saved" = File.read!("/tmp/checkpoint-bench")
           IO.puts("restored 42")
           System.halt(0)
         end)}
      end
    end
    """

    {:ok, %{dir: app}} =
      Kettlecorn.Source.compile(%{"lib/checkpoint_bench_app.ex" => source},
        runtime: runtime,
        app: :checkpoint_bench_app,
        mod: CheckpointBenchApp,
        out: Path.join(dir, "app")
      )

    cli = Path.join([runtime, "bin", "kettlecorn-run"])
    cli_args = ["--runtime", runtime, "--max-memory", to_string(max_memory)]
    env = [{"XDG_CACHE_HOME", Path.join(dir, "cli-cache")}]

    save_boot = fn path ->
      System.cmd(cli, cli_args ++ ["--app", app, "--save-checkpoint", path], env: env)
    end

    baseline = Path.join(dir, "boot.kc")
    {output, 0} = save_boot.(baseline)
    digest = String.trim(output)
    <<_::256>> = Base.decode16!(digest, case: :mixed)
    IO.puts("Boot checkpoint archive: #{File.stat!(baseline).size} bytes")

    generations = :atomics.new(1, [])
    next_generation = fn _ -> :atomics.add_get(generations, 1, 1) - 1 end

    restore_boot = fn generation ->
      restore_args = [
        "--restore-checkpoint",
        baseline,
        "--checkpoint-digest",
        digest,
        "--checkpoint-generation",
        to_string(generation)
      ]

      System.cmd(
        "sh",
        ["-c", ~S[printf 'verify\n' | "$@"], "restore", cli] ++ cli_args ++ restore_args,
        env: env
      )
    end

    {"restored 42\n", 0} = restore_boot.(next_generation.(nil))

    CheckpointBench.run(
      %{
        "CLI save boot checkpoint" =>
          {fn -> save_boot.(archive) end,
           after_each: fn {stdout, 0} ->
             <<_::256>> = Base.decode16!(String.trim(stdout), case: :mixed)
             File.rm!(archive)
           end},
        "CLI restore boot checkpoint, cached image" =>
          {restore_boot,
           before_each: next_generation, after_each: fn {"restored 42\n", 0} -> :ok end}
      },
      time
    )

    :ok
  end)
