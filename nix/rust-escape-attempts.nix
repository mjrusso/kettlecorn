{ runtime, buildRustExample }:
buildRustExample {
  name = "escape-attempts";
  packageArgs = {
    doCheck = false;

    doInstallCheck = true;
    installCheckPhase = ''
      runHook preInstallCheck
      HOME="$TMPDIR/home" "$out/bin/escape-attempts" ${runtime}
      runHook postInstallCheck
    '';
  };
}
