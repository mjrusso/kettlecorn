# Agent instructions

Use direct, literal language.

## Commits

Use Conventional Commits with the area as the scope, for example
`feat(guest): add Kettlecorn.HTTP` or `fix(run): start apps before IEx`.
Scopes: `nix` (flake.nix, nix/), `otp` (patches/otp), `c` (the compat layer),
`guest` (guest/), `host` (host/), `run` (bin/kettlecorn-run), `examples`,
`docs`, `launcher` (rust/). Use `ci` for GitHub Actions and `chore` for
repository tooling. Keep each commit focused on one area.

## Development documentation

[The development guide](host/guides/development.md) describes the repository
layout, build stages, contributor setup, checks, and pinned versions.
[The architecture guide](host/guides/architecture.md) describes the host,
native launcher, guest, and OTP patches. Keep those guides current when changing
their areas.
Put new emulator code in `c/`; keep OTP patches to the hooks that call it.

## Environment

Run everything in `nix develop` (or `nix develop .#ci -c COMMAND`). The shell
keeps Mix and Hex in `.nix-mix/` and `.nix-hex/` under the directory it was
entered from: enter it from this directory. `just deps` installs Hex,
fetches the host library's dev dependencies and builds the runtime. Configure
the binary cache before building. Changes to `patches/otp/`, C build
inputs, `nix/otp.nix`, `nix/toolchain.nix`, the Wasmtime source pin in
`rust/Cargo.toml` and `flake.nix`, or pinned inputs can rebuild OTP.
The compatibility build excludes C documentation, native tests, and the OTP
integration files; `nix/otp.nix` depends on the integration files separately.

## Binary cache

Use the [development guide's cache instructions](host/guides/development.md#binary-cache).
Never commit the Cachix write token or paste it into logs or messages.

## Checks

Before finishing a change, run:

- `just lint typecheck`: formatting (Rust, Nix, host and guest Elixir),
  `mix deps.unlock --check-unused`, Credo with ExSlop and ExDNA, Reach's
  architecture check (`host/.reach.exs`), compilation with warnings as errors,
  Clippy, Dialyzer, and the compile-time cycle check.
- `just notebooks`: runs the notebooks' cells (`host/notebooks`) against the
  runtime, skipping their two setup cells. Update the notebooks when the API
  they show changes.
- `just test`: the native C stdio tests, the host library's tests against
  the runtime, the cooked example apps, and the fork search example.
- `nix flake check`: every build stage, Rust tests, host tests and notebook
  cells in the Nix sandbox, and the `kettlecorn-run` check (scripts, `-e`,
  IEx). `just test` also checks the CLI with cooked apps. Run
  `nix flake check` after any change to the build, native launcher, guest,
  `bin/kettlecorn-run` or examples.

Fix every failure. Keep Credo and duplication findings at zero; fix findings
rather than weakening `.credo.exs`. `just format` formats Nix and Elixir;
`cargo fmt --manifest-path rust/Cargo.toml` and
`cargo fmt --manifest-path examples/rust/Cargo.toml --all` format Rust.
`just docs` builds the host library's documentation (ExDoc), rejects
warnings, and checks local HTML links. Run it after documentation changes.

`host/.reach.exs` encodes invariants below as call rules: nothing calls
`binary_to_term`, only `Kettlecorn.VM` opens ports, only `Dir`, `Runtime`, and
`Mix.Tasks.Kettlecorn.Run` run external commands, only `Cook` turns strings
into atoms, and the guest and launcher decoders listed in `host/.reach.exs`
do no I/O. A new caller of one of these changes an invariant: update the
rule and its comment with it.

`host/test/property_test.exs` checks ETF and frame decoding and exercises
reload replies, launcher report parsers, checkpoint control replies, archive
restore, and proxy timeout events with StreamData. Extend those
properties when changing the decoders. They must handle malformed input
without raising or creating atoms.

`just bench` runs the benchmarks (`host/bench/startup.exs`: VM start, cold
and warm, and checkpoint restores; `host/bench/checkpoints.exs`: checkpoint
save, pause and resume, and CLI save and restore; `host/bench/workloads.exs`:
round trips and programs, guest against native; `host/bench/memory.exs`:
memory per idle launcher process, Linux only; `rust/benches/embedding.rs`:
the Rust embedding API, including checkpoint operations). They aren't
checks; run them when a change may affect performance (the emulator flags,
the protocol, `Kettlecorn.VM`). Keep benchmark results outside the source
tree. The [performance guide](host/guides/performance.md) describes the
suites and how to run them locally.

CI (`.github/workflows/kettlecorn.yml`) runs `nix flake check` and `just test-apps`
on Linux and macOS on every push and pull request. Both platforms run
`just test-runtime-cache` against a locally built release archive, including
the Rust installer tests. The Linux checks job also runs
`just lint typecheck docs`, `just test-fork-search`, `just test-rust-examples`,
and `just test-network` (the dependency resolver against repo.hex.pm).

## Invariants

- The guest is untrusted. The host decodes guest ETF payloads with
  `Kettlecorn.ETF` (no new atoms, no funs, no structs of host modules), never
  with `binary_to_term/1`, and treats it as data. Structs whose module atom
  exists on the host arrive as `Kettlecorn.Struct`; unknown module atoms stay
  in ordinary maps as `{:unknown_atom, name}`. Application commands also
  return launcher JSON reports that may contain guest data. Parse those reports
  as data without creating atoms.
- The guest decodes host payloads with `ERL_NIF_BIN2TERM_SAFE`: no new atoms.
- VMs started by users have network and HTTP grants off by default
  (`network: true`, `http: true`, `--network`, `--http` opt in). `beam.wasm` doesn't
  import `wasi:http`; only `beam-http.wasm` does.
- Private-root population is implemented in the Rust launcher and invoked by
  both entrypoints. It skips the checkpoint image cache directories (the
  configured location and the per-user default) inside copied directories
  and refuses a copy source inside one. The host and CLI select
  certificates. Only native code reads the guest certificate destination
  from launch config.
- Each VM runs on a private copy of the runtime's root, made by the Rust
  launcher's `--prepare-root` operation. The launcher makes the copy
  writable because the Nix store is read-only for non-root users. A VM can
  mount that copy read-only. A restored VM runs on a
  private copy of the root stored in its archive.
- Rust runtime preparation owns reusable engines and compiled components, and
  serializes compilation across clones. Executions own their stores and
  cancellation state; running a guest submits no compilation work.
- Launcher output reaches the host VM through one-at-a-time socket records
  capped at 64 KiB, before decoding or owner delivery. Re-arm delivery only
  after frame processing, including when no owner is configured.
- Source compilation, composition, and reload protect runtime applications
  and modules, including OTP, Elixir, Mix, and `kettlecorn_guest`. `Runtime::compile`
  also rejects any newly compiled module that already exists in the runtime.
  Mix compilation checks the result against the same protected application
  and module rules as composition. `launch/libraries` (written by
  `nix/runtime.nix`) lists the runtime libraries bundles may replace.
- Call reports come from a guest that runs no program code, and the bundle
  published with a report holds exactly the stripped `.beam` files the report
  describes. Never compute the report in the compiler guest.
- Mix project compilation reads `mix.lock` as literal data in a guest that runs
  no package code, and downloads packages only with an HTTP grant limited to
  repo.hex.pm. Project and package code runs only in guests with no grants.
  Every tarball must match the lock's checksum. Dependency resolution reads
  `mix.exs` in a guest with no grants; the host checks the requirements before
  the guest that reaches repo.hex.pm gets them.
- No native code in the guest: no NIFs or ports beyond what is linked into
  the emulator. `Kettlecorn.Cook` warns about `.so` files in `priv/`.
- Bundled guest and cooked `.beam` files are compiled with the host Erlang/Elixir from the
  flake, which must have the guest's OTP major release (the flake asserts it)
  and Elixir version. The source and Mix compilation APIs in Rust and
  `Kettlecorn.Source` build application `.beam` files in separate guests using
  the runtime's compilers.
- Guest arguments and environment are defined in `nix/runtime.nix` and written
  to the runtime's `launch/` files. The Rust library reads them for both host
  VMs and `bin/kettlecorn-run`. Engine configuration and grants are implemented
  in `rust/`. Keep the `-Mea min` emulator flag (plain `malloc`): ERTS's
  allocators fragment WebAssembly memory, and a host integration test catches
  that. Cooked applications are copied to `/app`; `Kettlecorn.Boot` loads
  their code and configuration.
- Both host programs and `bin/kettlecorn-run` start a VM's applications
  through `Kettlecorn.Boot`.
- The protocol in `PROTOCOL.md` is shared by `c/src/framing.c`, the bridge in
  `c/nif/kettlecorn_bridge.c`, the guest app and
  `host/lib/kettlecorn/protocol.ex` (Elixir's frames and envelopes), and
  `rust/src/protocol/mod.rs` (Rust's frames and proxy call payloads). The
  launcher control socket is shared by `rust/src/cli/live_checkpoint.rs`,
  `Kettlecorn.VM.Checkpoint.Control` (message encoding) and
  `Kettlecorn.VM.Checkpoint` (when each message is sent). The
  `{"checkpoint", id}` call and its replies are shared by
  `guest/lib/kettlecorn/snapshot.ex`, `Kettlecorn.Protocol.checkpoint_frame/1`
  and `rust/src/protocol/mod.rs`. Update the affected owners and
  `PROTOCOL.md` together.
- The checkpoint WIT (`c/snapshot/world.wit`) is shared by `c/src/parking.c`
  and `rust/src/engine/mod.rs` (the linker imports and the `resume` call);
  the runtime manifest's `imports` lists its
  functions. Change the `KCSNAP01` format tag in
  `rust/src/engine/snapshot/portable.rs` when the archive layout changes.

## Releases

`RELEASING.md` covers the GitHub runtime archives, the Hex package from
`host/`, and the crates.io package from `rust/`. In `.github/workflows/kettlecorn.yml`, the
`release-archives` job builds the runtime archives and the `release` job
publishes them for tag `v<version>`.
Run `just release-checksums <version>` after the archives are published to
record the same checksums in `host/priv/checksums.txt` and `rust/checksums.txt`.
Keep `host/VERSION` and the crate version in `rust/Cargo.toml` in sync. Bump
the protocol version, `host/PROTOCOL_VERSION`, for any incompatible protocol
change: the library refuses runtimes with another one.

## Pinned inputs

- Versions come from the flake inputs (Popcorn tracks main; OTP, Elixir and
  wasi-libc are pinned to a tag or commit in `flake.nix`), nixpkgs, and the
  Wasmtime dependency pin in `rust/Cargo.toml`. The
  development guide's versions table is generated (`just docs-versions`), and
  `nix flake check` fails when it's stale.
- `just update-elixir` (latest Elixir release), `just update-popcorn`
  (Popcorn's latest commit), `just update` (every input). Run
  `nix flake check` after each. A new OTP release must match the host Erlang
  in nixpkgs, and every patch must still apply. An updated wasi-libc must
  still accept `c/snapshot/wasi-libc.patch`.
- To update Wasmtime, edit the four exact `=` pins in `rust/Cargo.toml`,
  run `cargo update -p wasmtime` with each manifest
  (`rust/Cargo.toml` and `examples/rust/Cargo.toml`), refresh the
  source hash in `flake.nix`, run `just docs-versions`, then run
  `nix flake check`. Keep the version in the fetched source's name so a stale
  hash cannot reuse another release's source tree.
- After editing `guest/hex/mix.exs`, run `just update-guest-deps` to refresh
  `mix.lock` and the `fetchMixDeps` hash (it fails, restoring the old hash,
  when the build fails for another reason). A stale hash goes unnoticed
  locally, because Nix reuses the existing output for an unchanged hash,
  and fails in CI. Verify with `nix build --rebuild .#guestDeps.mixFodDeps`.
- The host tests' hash in `nix/host-tests.nix` must be refreshed after
  `host/mix.lock` or `host/mix.exs` changes (verify with
  `nix build --rebuild .#checks.x86_64-linux.host-tests.mixFodDeps`).
