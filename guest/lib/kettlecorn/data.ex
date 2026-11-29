defmodule Kettlecorn.Data do
  @moduledoc false

  @max_value_terms 1_000_000
  @max_value_depth 508

  def default_limits, do: {@max_value_terms, @max_value_depth}

  def bounded_plain?(value, limits \\ default_limits())

  def bounded_plain?(value, {terms, depth}) do
    walk(value, min(terms, @max_value_terms), min(depth, @max_value_depth)) != :no
  end

  defp walk(_value, n, depth) when n <= 0 or depth < 0, do: :no
  defp walk(v, n, _depth) when is_number(v) or is_binary(v) or is_atom(v), do: n - 1
  defp walk(v, n, depth) when is_list(v), do: walk_list(v, n - 1, depth - 1)
  defp walk(v, n, depth) when is_tuple(v), do: walk_list(Tuple.to_list(v), n - 1, depth - 1)
  # Avoid protocol dispatch on guest structs.
  defp walk(v, n, depth) when is_map(v), do: walk_pairs(:maps.iterator(v), n - 1, depth - 1)
  defp walk(_value, _n, _depth), do: :no

  defp walk_list([], n, _depth), do: n

  defp walk_list([head | tail], n, depth) do
    case walk(head, n, depth) do
      :no -> :no
      n -> walk_list(tail, n, depth)
    end
  end

  defp walk_list(_improper, _n, _depth), do: :no

  defp walk_pairs(iterator, n, depth) do
    case :maps.next(iterator) do
      :none ->
        n

      {key, value, rest} ->
        with n when is_integer(n) <- walk(key, n - 1, depth),
             n when is_integer(n) <- walk(value, n, depth) do
          walk_pairs(rest, n, depth)
        end
    end
  end
end
