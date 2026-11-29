{ lib, hexTarball, linkFarm, runtime, buildRustExample }:
let
  lock = ../examples/rust/curve-plugins/trusted/mix.lock;
  lines = lib.splitString "\n" (builtins.readFile lock);
  # Mix writes one lock entry per line, between the map delimiters.
  entries = builtins.filter (line: !(builtins.elem line [ "%{" "}" "" ])) lines;
  package = line:
    let
      match = builtins.match ''[[:space:]]*"[^"]+": [{]:hex, :([a-zA-Z0-9_]+), "([^"]+)", .*, "hexpm", "([0-9a-f]{64})"[}],?'' line;
      name = builtins.elemAt match 0;
      version = builtins.elemAt match 1;
    in
    assert lib.assertMsg (match != null) "invalid Hex entry in ${toString lock}: ${line}";
    {
      name = "${name}-${version}.tar";
      path = hexTarball name version (builtins.elemAt match 2);
    };
  packages = linkFarm "curve-plugins-packages" (map package entries);
in
buildRustExample {
  name = "curve-plugins";
  extraSources = [ ../examples/rust/curve-plugins/trusted ];
  packageArgs = {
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

      expect_failure() {
        local expected_status=$1 diagnostic=$2 status=0
        shift 2
        run "$@" 2> failure.log || status=$?
        grep -F "$diagnostic" failure.log
        test "$status" -eq "$expected_status"
      }

      expect_failure 1 'lock does not accept --packages' lock "$plugins/spline"
      expect_failure 1 'kind: invalid enum value' draw "$plugins/spline" kind=bogus
      expect_failure 2 'Plugin calls Zoi.refine/2' draw "$plugins/hidden_call"
      expect_failure 2 'curves does not match the trusted build' draw "$plugins/tampered"
      expect_failure 2 'the plugin has configuration' draw "$plugins/configured"
      expect_failure 2 "the plugin's start module is not one of its modules" draw "$plugins/started"

      runHook postInstallCheck
    '';
  };
}
