{ lib, craneLib, callPackage, members }:
let
  rustCommon = callPackage ./rust-common.nix { };
  workspace = builtins.fromTOML (builtins.readFile ../examples/rust/Cargo.toml);
  files = lib.fileset.unions ([
    ../examples/rust/Cargo.toml
    ../examples/rust/Cargo.lock
    ../rust/Cargo.toml
    ../rust/build.rs
    ../rust/src
  ] ++ lib.concatMap
    (name: [
      (../examples/rust + "/${name}/Cargo.toml")
      (../examples/rust + "/${name}/src")
    ])
    workspace.workspace.members);
  source = extra: lib.fileset.toSource {
    root = ../.;
    fileset = lib.fileset.union files (lib.fileset.unions extra);
  };
  common = rustCommon.cargoArgs ../examples/rust/Cargo.lock // {
    src = source [ ];
    cargoToml = ../examples/rust/Cargo.toml;
    postPatch = ''
      cd examples/rust
    '';
  };
  cargoArtifacts = craneLib.buildDepsOnly (common // {
    pname = "kettlecorn-rust-example-dependencies";
    version = "unversioned";
    doCheck = false;
    extraDummyScript = ''
      cp ${../examples/rust/Cargo.lock} "$out/examples/rust/Cargo.lock"
    '';
    buildPhaseCargoCommand = lib.concatMapStringsSep "\n"
      (name: "cargoWithProfile build --locked -p ${name}")
      members;
  });
in
{ name, extraSources ? [ ], extraInputs ? [ ], packageArgs }:
let
  cargo = builtins.fromTOML (builtins.readFile (../examples/rust + "/${name}/Cargo.toml"));
  selection = "-p ${name}";
in
craneLib.buildPackage (common // {
  inherit cargoArtifacts;
  pname = cargo.package.name;
  inherit (cargo.package) version;
  src = source ([ ../rust/benches ../rust/examples ] ++ extraSources);
  cargoBuildExtraArgs = selection;
  cargoTestExtraArgs = selection;
  meta.mainProgram = name;
} // packageArgs // {
  nativeBuildInputs = common.nativeBuildInputs ++ extraInputs;
})
