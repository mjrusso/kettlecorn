defmodule ForkSearch.System do
  @moduledoc """
  A system under test: how to boot, fork, drive and check it.

  An *instance* is a running copy (one VM, or a cluster of VMs and its
  network). A *checkpoint* is the data needed to restore an instance: archive
  paths, their trusted digests, and any host-side state. Commands are
  plain data, so a failing sequence can be stored, shrunk and replayed.
  """

  @type config :: map()
  @type instance :: term()
  @type command :: term()
  @type context :: %{next_id: non_neg_integer()}

  @callback search_limits() :: %{max_checkpoints: pos_integer(), ids_per_command: pos_integer()}

  @doc "Boots and seeds an instance."
  @callback boot(config()) :: instance()

  @doc "Starts an instance from a checkpoint, taking generations from `pool`."
  @callback restore(config(), ForkSearch.Checkpoint.t(), pool :: pid()) :: instance()

  @doc "Saves the instance's current state under `dir`. The instance keeps running."
  @callback capture(instance(), dir :: Path.t()) :: ForkSearch.Checkpoint.t()

  @callback observe(instance()) :: map()

  @doc "A coarse summary of an observation. New signatures add checkpoints to the corpus."
  @callback signature(observation :: map()) :: term()

  @doc "Chooses the next command from what the instance looks like now."
  @callback next_command(observation :: map(), :rand.state(), context()) ::
              {command(), :rand.state(), context()}

  @callback run(instance(), command()) :: :ok

  @doc "Lets in-flight work finish and returns violated invariants. Changes the instance."
  @callback check(instance()) :: [String.t()]

  @doc "Commands that remove parts of the state the given commands don't involve."
  @callback focus(commands :: [command()]) :: [command()]

  @doc "Host-readable state of the parts the commands involve."
  @callback inspect_state(instance(), commands :: [command()]) :: term()

  @callback describe(command()) :: String.t()

  @callback stop(instance()) :: :ok

  @doc false
  def bucket(0), do: 0
  def bucket(1), do: 1
  def bucket(n) when n < 5, do: 2
  def bucket(_), do: 3
end
