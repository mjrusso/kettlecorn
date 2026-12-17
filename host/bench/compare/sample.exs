defmodule Bench.Sample do
  alias Bench.Programs

  @warmups 3
  @directories 16
  @files_per_directory 128
  @file_bytes 512

  def run(count, fixture) do
    write_fixture(fixture)

    files =
      for _ <- 1..(count + 1) do
        {us, [file_count, bytes, id_sum]} = :timer.tc(fn -> read_fixture(fixture) end)
        %{us: us, result: %{file_count: file_count, bytes: bytes, id_sum: id_sum}}
      end

    timings =
      Map.new(Programs.workloads(), fn {label, task} ->
        samples =
          for _ <- 1..(count + @warmups) do
            :erlang.garbage_collect()
            {us, result} = :timer.tc(fn -> Programs.run(task) end)
            %{us: us, result: :erlang.phash2(result)}
          end

        {label, Enum.drop(samples, @warmups)}
      end)

    %{
      elixir: System.version(),
      erts: to_string(:erlang.system_info(:version)),
      schedulers: :erlang.system_info(:schedulers_online),
      workloads: timings,
      files: files
    }
    |> JSON.encode!()
    |> IO.puts()

    for line <- IO.stream(:stdio, :line) do
      IO.puts(String.to_integer(String.trim(line)) + 1)
    end
  end

  defp write_fixture(root) do
    for directory <- 1..@directories do
      path = Path.join(root, Integer.to_string(directory))
      File.mkdir_p!(path)

      for entry <- 1..@files_per_directory do
        id = (directory - 1) * @files_per_directory + entry

        File.write!(
          Path.join(path, Integer.to_string(entry)),
          <<id::16, 0::size(@file_bytes * 8 - 16)>>
        )
      end
    end

    :ok
  end

  defp read_fixture(root) do
    for directory <- File.ls!(root),
        path = Path.join(root, directory),
        entry <- File.ls!(path),
        reduce: [0, 0, 0] do
      [files, bytes, sum] ->
        file = Path.join(path, entry)
        %File.Stat{size: size} = File.stat!(file)
        contents = File.read!(file)
        ^size = byte_size(contents)
        <<id::16, _::binary>> = contents
        [files + 1, bytes + size, sum + id]
    end
  end
end
