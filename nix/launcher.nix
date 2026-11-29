{ lib, craneLib, buildPackages, callPackage, runtime }:
let
  rustCommon = callPackage ./rust-common.nix { };
  cargo = builtins.fromTOML (builtins.readFile ../rust/Cargo.toml);
  cargo-auditable = buildPackages.cargo-auditable;
  auditable = !cargo-auditable.meta.broken;
  launcherTarget = "--bin kettlecorn-launch";
  launcherFiles = lib.fileset.unions [
    ../rust/Cargo.lock
    ../rust/Cargo.toml
    ../rust/benches
    ../rust/build.rs
    ../rust/examples
    ../rust/src
  ];
  common = rustCommon.cargoArgs ../rust/Cargo.lock // {
    pname = "kettlecorn-launcher";
    version = cargo.package.version;
    src = lib.fileset.toSource { root = ../rust; fileset = launcherFiles; };
    cargoExtraArgs = "--locked --features cli";
  };
  cargoArtifacts = craneLib.buildDepsOnly (common // {
    doCheck = false;
    buildPhaseCargoCommand = "cargoWithProfile build ${common.cargoExtraArgs} ${launcherTarget}";
  });
in
assert lib.all (name: cargo.dependencies.${name}.version == cargo.dependencies.wasmtime.version)
  [ "wasmtime-wasi" "wasmtime-wasi-http" ];
{
  package = craneLib.buildPackage (common // {
    inherit cargoArtifacts;
    nativeBuildInputs = common.nativeBuildInputs ++ lib.optional auditable cargo-auditable;
    # cargoWithProfile inserts the flag after its first argument. Auditable needs it after build.
    cargoBuildCommand = if auditable then "cargo auditable build --release" else "cargoWithProfile build";
    cargoBuildExtraArgs = launcherTarget;
    doCheck = false;
    postInstall = ''
      mkdir -p $out/share/licenses/kettlecorn-launcher
      for crate in "$cargoVendorDir"/*; do
        [ -d "$crate" ] || continue
        dest=$out/share/licenses/kettlecorn-launcher/$(basename "$crate")
        mkdir -p "$dest"
        find -L "$crate" -maxdepth 2 -type f \( -iname 'license*' -o -iname 'copying*' -o -iname 'notice*' -o -iname 'copyright*' \) -exec cp --backup=numbered '{}' "$dest/" \;
        [ -n "$(ls -A "$dest")" ] || cp "$crate/Cargo.toml" "$dest/"
      done
    '' + rustCommon.useSystemIconv "kettlecorn-launch";
    meta.mainProgram = "kettlecorn-launch";
  });

  tests = craneLib.cargoTest (common // {
    inherit cargoArtifacts;
    src = lib.fileset.toSource {
      root = ../rust;
      fileset = lib.fileset.union launcherFiles ../rust/tests;
    };
    doInstallCargoArtifacts = false;
    env.KETTLECORN_TEST_RUNTIME = toString runtime;
    preCheck = ''
      export XDG_CACHE_HOME=$TMPDIR/cache
    '';
  });
}
