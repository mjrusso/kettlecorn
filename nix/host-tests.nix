# fetchMixDeps uses host/mix.lock for test dependencies; dev-only check
# tools aren't fetched.
{ lib, beamPackages, unixtools, runtime }:
let
  version = "unversioned";
  projectFiles = [
    ../host/mix.exs
    ../host/mix.lock
    ../host/VERSION
  ];
  mixFodDeps = beamPackages.fetchMixDeps {
    pname = "kettlecorn-host-tests-deps";
    inherit version;
    src = lib.fileset.toSource {
      root = ../host;
      fileset = lib.fileset.unions projectFiles;
    };
    mixEnv = "test";
    hash = "sha256-yoGtZV0jawqa1/oHRH+j6WqhPYVCukdY3aEgljolq/c=";
  };
  check = name: files: command: beamPackages.mixRelease {
    pname = "kettlecorn-${name}";
    inherit version mixFodDeps;
    src = lib.fileset.toSource {
      root = ../host;
      fileset = lib.fileset.unions (projectFiles ++ [
        ../host/PROTOCOL_VERSION
        ../host/lib
        ../host/priv
      ] ++ files);
    };
    mixEnv = "test";
    nativeBuildInputs = [ unixtools.ps ];
    env.KETTLECORN_RUNTIME = "${runtime}";
    removeCookie = false;
    dontFixup = true;
    buildPhase = ''
      runHook preBuild
      export XDG_CACHE_HOME=$TMPDIR/cache
      ${command}
      runHook postBuild
    '';
    installPhase = "touch $out";
  };
in
{
  host-tests = check "host-tests" [ ../host/test ] ''
    mix test --max-cases 4
  '';
  notebooks = check "notebooks" [ ../host/notebooks ../host/scripts/livebook_test.exs ] ''
    for nb in notebooks/*.livemd; do mix run scripts/livebook_test.exs "$nb"; done
  '';
}
