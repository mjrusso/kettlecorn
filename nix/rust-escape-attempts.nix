{ runtime, buildRustExample }:
buildRustExample "escape-attempts" {
  doCheck = false;

  doInstallCheck = true;
  installCheckPhase = ''
    runHook preInstallCheck
    HOME="$TMPDIR/home" "$out/bin/escape-attempts" ${runtime} ${../examples/rust/escape-attempts/attempts}
    runHook postInstallCheck
  '';
}
