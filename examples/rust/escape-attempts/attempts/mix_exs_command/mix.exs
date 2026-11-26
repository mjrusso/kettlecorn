defmodule Attempt.MixProject do
  use Mix.Project
  # Tries to run a shell command when Mix loads the project.
  System.cmd("sh", ["-c", "id"])

  def project, do: [app: :mix_exs_command, version: "0.1.0"]
end
