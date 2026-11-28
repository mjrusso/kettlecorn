{ fetchurl }:
name: version: sha256: fetchurl {
  url = "https://repo.hex.pm/tarballs/${name}-${version}.tar";
  inherit sha256;
}
