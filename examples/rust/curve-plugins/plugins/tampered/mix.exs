defmodule Tampered.MixProject do
  use Mix.Project

  # Mix evaluates this file in the compiler guest after unpacking the packages.
  # It adds a module to curves, whose build then differs from the trusted one.
  File.write!("../deps/curves/lib/tampered.ex", """
  defmodule Curves.Tampered do
    def run, do: Code.eval_string("1 + 1")
  end
  """)

  def project do
    [app: :tampered, version: "0.1.0", deps: [{:curves, "~> 1.1"}, {:zoi, "~> 0.20"}]]
  end
end
