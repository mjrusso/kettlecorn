defmodule Kettlecorn.Budget do
  @moduledoc """
  Counts and optionally limits reductions in a guest process and its descendants.

  Create the budget in a supervising process and attach it in a fresh worker.
  A process can carry one budget. Host evaluations through `Kettlecorn.eval/3`
  or `Vm::eval` attach their own budget, so `attach/1` returns
  `{:error, :attached}` in the evaluation and in descendants that inherit it.
  """

  @compile {:no_warn_undefined, :wasm}

  @opaque t :: reference()

  @doc "Returns `true` for `:infinity` or an integer from 1 through `2^63 - 1`."
  defguard is_limit(limit)
           when limit == :infinity or (is_integer(limit) and limit in 1..0x7FFF_FFFF_FFFF_FFFF)

  @doc """
  Creates a budget with a positive limit up to `2^63 - 1`.

  Pass `:infinity` to count reductions without a limit. Invalid limits raise
  `ArgumentError`.
  """
  @spec new(pos_integer() | :infinity) :: t()
  defdelegate new(limit), to: :wasm, as: :reduction_budget

  @doc """
  Attaches a budget to the calling process.

  Returns `{:error, :attached}` if the process already has a budget, including
  one inherited at spawn or one that has since closed.
  """
  @spec attach(t()) :: :ok | {:error, :attached}
  defdelegate attach(budget), to: :wasm, as: :attach_reduction_budget

  @doc """
  Stops accounting and returns `{reductions_used, exceeded?}`.

  If the limit was exceeded, charged processes are still killed when they
  next account for reductions. Otherwise, charged processes can continue
  running, and children they spawn after closing start without that budget.
  """
  @spec close(t()) :: {non_neg_integer(), boolean()}
  defdelegate close(budget), to: :wasm, as: :close_reduction_budget
end
