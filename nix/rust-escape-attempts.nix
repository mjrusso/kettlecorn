{ lib
, rustPlatform
, runtime
,
}:
let
  project = "examples/rust/escape-attempts";
  cargo = builtins.fromTOML (builtins.readFile ../examples/rust/escape-attempts/Cargo.toml);
in
rustPlatform.buildRustPackage {
  pname = cargo.package.name;
  inherit (cargo.package) version;
  src = lib.fileset.toSource {
    root = ../.;
    fileset = lib.fileset.unions [
      ../examples/rust/escape-attempts/Cargo.lock
      ../examples/rust/escape-attempts/Cargo.toml
      ../examples/rust/escape-attempts/src
      ../rust/Cargo.toml
      ../rust/build.rs
      ../rust/src
    ];
  };
  cargoRoot = project;
  buildAndTestSubdir = project;
  cargoLock.lockFile = ../examples/rust/escape-attempts/Cargo.lock;
  doCheck = false;

  # The program exits nonzero when an attempt's outcome is not the expected one.
  doInstallCheck = true;
  installCheckPhase = ''
    runHook preInstallCheck
    HOME="$TMPDIR/home" "$out/bin/escape-attempts" ${runtime} ${../examples/rust/escape-attempts/attempts}
    runHook postInstallCheck
  '';

  meta.mainProgram = "escape-attempts";
}
