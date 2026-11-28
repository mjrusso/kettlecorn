{ lib, stdenv, rustPlatform, craneLib, pkg-config, cmake, perl, darwin, members }:
let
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
  common = {
    src = source [ ];
    cargoToml = ../examples/rust/Cargo.toml;
    cargoVendorDir = rustPlatform.importCargoLock { lockFile = ../examples/rust/Cargo.lock; };
    strictDeps = true;
    nativeBuildInputs = [ pkg-config cmake perl ]
      ++ lib.optionals stdenv.hostPlatform.isDarwin [ darwin.autoSignDarwinBinariesHook ];
    postPatch = ''
      cd examples/rust
      cp ${../examples/rust/Cargo.lock} Cargo.lock
    '';
  };
  cargoArtifacts = craneLib.buildDepsOnly (common // {
    pname = "kettlecorn-rust-example-dependencies";
    version = "unversioned";
    doCheck = false;
    buildPhaseCargoCommand = lib.concatMapStringsSep "\n"
      (name: "cargoWithProfile build --locked -p ${name}")
      members;
  });
in
name: { extraSources ? [ ], ... }@args:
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
} // builtins.removeAttrs args [ "extraSources" "nativeBuildInputs" ] // {
  nativeBuildInputs = common.nativeBuildInputs ++ (args.nativeBuildInputs or [ ]);
})
