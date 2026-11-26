# Hex packages for the guests that resolve Mix projects' dependencies:
# hex_core reads and verifies the Hex registry, and hex_solver is Hex's
# version solver. Fetched by their Hex checksums and compiled directly:
# hex_core's rebar3 plugins can't be fetched in the sandbox, and neither
# package needs its application started. Produces $out/<app>/ebin, and
# $out/<app>/license: the package's LICENSE, or its metadata.config, which
# names the license.
{ stdenvNoCC, fetchurl, erlang, elixir }:
let
  hex = name: version: sha256: fetchurl {
    url = "https://repo.hex.pm/tarballs/${name}-${version}.tar";
    inherit sha256;
  };
  hexCore = hex "hex_core" hexCoreVersion "1971d16d188c58cf0042e21f19b185eb4f3f5c89678472c735952b696a8fc888";
  hexSolver = hex "hex_solver" hexSolverVersion "ffe530aa1e71084eaac60aaa2d37f134f2f2d7c89460e363e3051f3a837cb0c9";
  hexCoreVersion = "0.21.1";
  hexSolverVersion = "0.3.2";
in
stdenvNoCC.mkDerivation {
  pname = "kettlecorn-tool-packages";
  passthru.versions = { inherit hexCoreVersion hexSolverVersion; };
  version = "unversioned";
  dontUnpack = true;
  nativeBuildInputs = [ erlang elixir ];
  env.LANG = "C.UTF-8";

  buildPhase = ''
    runHook preBuild
    export HOME=$TMPDIR
    unpack() {
      mkdir -p "$1"
      tar -xOf "$2" contents.tar.gz | tar -xz -C "$1"
      tar -xOf "$2" metadata.config > "$1/metadata.config"
    }
    unpack hex_core ${hexCore}
    unpack hex_solver ${hexSolver}
    erlc -o hex_core/src hex_core/src/safe_erl_term.xrl
    mkdir -p $out/hex_core/ebin $out/hex_solver/ebin
    # hex_http first: other modules implement its behaviour.
    erlc -o $out/hex_core/ebin hex_core/src/hex_http.erl
    erlc -I hex_core/src -pa $out/hex_core/ebin -o $out/hex_core/ebin hex_core/src/*.erl
    # dev.ex defines a module only when compiled by Mix in the dev environment.
    elixirc -o $out/hex_solver/ebin $(find hex_solver/lib -name '*.ex' ! -name dev.ex)
    cp hex_core/LICENSE $out/hex_core/license
    cp hex_solver/metadata.config $out/hex_solver/license
    runHook postBuild
  '';
  dontInstall = true;
}
