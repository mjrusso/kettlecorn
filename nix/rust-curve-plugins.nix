{ lib
, rustPlatform
, fetchurl
, linkFarm
, runtime
,
}:
let
  project = "examples/rust/curve-plugins";
  cargo = builtins.fromTOML (builtins.readFile ../examples/rust/curve-plugins/Cargo.toml);
  # The tarballs the plugins' mix.lock files pin, by their outer checksums.
  hex = name: version: sha256: {
    name = "${name}-${version}.tar";
    path = fetchurl {
      url = "https://repo.hex.pm/tarballs/${name}-${version}.tar";
      inherit sha256;
    };
  };
  packages = linkFarm "curve-plugins-packages" [
    (hex "curves" "1.1.0" "67eeb0c51f1fdfd11843c08900a771bf750d45e54ec8581b9570a8e19db0d683")
    (hex "decimal" "3.2.0" "190bca80580ce61aa69bb0eacadd7677710205c770225c2c2c07e32a5c31b234")
    (hex "zoi" "0.20.0" "7a270e58f524c49887bf6a41c64c970c981f7aafcb5a86e0307d073775fdb6d0")
  ];
in
rustPlatform.buildRustPackage {
  pname = cargo.package.name;
  inherit (cargo.package) version;
  src = lib.fileset.toSource {
    root = ../.;
    fileset = lib.fileset.unions [
      ../examples/rust/curve-plugins/Cargo.lock
      ../examples/rust/curve-plugins/Cargo.toml
      ../examples/rust/curve-plugins/src
      ../examples/rust/curve-plugins/trusted
      ../rust/Cargo.toml
      ../rust/build.rs
      ../rust/src
    ];
  };
  cargoRoot = project;
  buildAndTestSubdir = project;
  cargoLock.lockFile = ../examples/rust/curve-plugins/Cargo.lock;

  doInstallCheck = true;
  installCheckPhase = ''
    runHook preInstallCheck

    export HOME="$TMPDIR/home"
    plugins=${../examples/rust/curve-plugins/plugins}
    expected=${../examples/rust/curve-plugins/expected}
    run() { "$out/bin/curve-plugins" ${runtime} "$@" --packages ${packages} --offline; }

    run draw "$plugins/spline" kind=monotone > spline.svg
    diff -u "$expected/spline-monotone.svg" spline.svg
    run draw "$plugins/easing" name=ease_out > easing.svg
    diff -u "$expected/easing-ease_out.svg" easing.svg

    status=0
    run draw "$plugins/spline" kind=bogus 2> invalid.log || status=$?
    test "$status" -eq 1
    grep -F 'kind: invalid enum value' invalid.log

    status=0
    run draw "$plugins/hidden_call" 2> refused.log || status=$?
    test "$status" -eq 2
    grep -F 'Plugin calls Zoi.refine/2' refused.log

    status=0
    run draw "$plugins/tampered" 2> tampered.log || status=$?
    test "$status" -eq 2
    grep -F 'curves does not match the trusted build' tampered.log

    status=0
    run draw "$plugins/configured" 2> configured.log || status=$?
    test "$status" -eq 2
    grep -F 'the plugin has configuration' configured.log

    status=0
    run draw "$plugins/started" 2> started.log || status=$?
    test "$status" -eq 2
    grep -F "the plugin's start module is not one of its modules" started.log

    runHook postInstallCheck
  '';

  meta.mainProgram = "curve-plugins";
}
