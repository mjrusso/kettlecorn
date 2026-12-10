Path.wildcard(Path.join([__DIR__, "lib", "**", "*.ex"]))
|> Kernel.ParallelCompiler.compile(return_diagnostics: true)
|> case do
  {:ok, _modules, _diagnostics} -> :ok
  {:error, _errors, _diagnostics} -> System.halt(1)
end
