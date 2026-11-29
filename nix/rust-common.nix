{ lib, stdenv, rustPlatform, pkg-config, cmake, perl, libiconv, darwin }:
{
  cargoArgs = lockFile: {
    cargoVendorDir = rustPlatform.importCargoLock { inherit lockFile; };
    strictDeps = true;
    nativeBuildInputs = [ pkg-config cmake perl ]
      ++ lib.optionals stdenv.hostPlatform.isDarwin [ darwin.autoSignDarwinBinariesHook ];
  };

  useSystemIconv = name: lib.optionalString stdenv.hostPlatform.isDarwin ''
    install_name_tool -change ${lib.getLib libiconv}/lib/libiconv.2.dylib \
      /usr/lib/libiconv.2.dylib "$out/bin/${name}"
  '';
}
