{ runtime, buildRustExample }:
buildRustExample {
  name = "escape-attempts";
  packageArgs = {
    doCheck = false;

    doInstallCheck = true;
    installCheckPhase = ''
      runHook preInstallCheck
      project=${../examples/rust/escape-attempts}
      HOME="$TMPDIR/home" "$out/bin/escape-attempts" ${runtime} "$project/attempts"
      runHook postInstallCheck
    '';
  };
}
