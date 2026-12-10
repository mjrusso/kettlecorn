Code.eval_file("build.exs", __DIR__)
ExUnit.start(autorun: false, timeout: 600_000)
Code.require_file("test/fork_search_test.exs", __DIR__)
System.halt(if ExUnit.run().failures == 0, do: 0, else: 1)
