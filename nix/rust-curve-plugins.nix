{ lib, hexTarball, linkFarm, runtime, buildRustExample }:
let
  lock = ../examples/rust/curve-plugins/trusted/mix.lock;
  lines = lib.splitString "\n" (builtins.readFile lock);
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
buildRustExample "curve-plugins" {
  extraSources = [ ../examples/rust/curve-plugins/trusted ];
  doInstallCheck = true;
  installCheckPhase = ''
    runHook preInstallCheck

    export HOME="$TMPDIR/home"
    plugins=${../examples/rust/curve-plugins/plugins}
    expected=${../examples/rust/curve-plugins/expected}
    for plugin in "$plugins"/*; do cmp "${lock}" "$plugin/mix.lock"; done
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
}
