{
  description = "Run Elixir and Erlang in a WebAssembly sandbox from the CLI, Elixir, or Rust";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    flake-utils.url = "github:numtide/flake-utils";
    crane.url = "github:ipetkov/crane";

    # Popcorn (Software Mansion): its OTP patch stack. Tracks main; the commit
    # is pinned in flake.lock (`just update-popcorn`).
    popcorn = {
      url = "github:software-mansion/popcorn";
      flake = false;
    };
    # Erlang/OTP for the guest. Its major release must be the host Erlang's
    # (nixpkgs' beamMinimal29Packages; the build checks).
    otp = {
      url = "github:erlang/otp/OTP-29.1.3";
      flake = false;
    };
    # Elixir, for the guest and the host side alike: built with nixpkgs'
    # Elixir 1.20 builder from this tag (`just update-elixir`).
    elixir = {
      url = "github:elixir-lang/elixir/v1.20.5";
      flake = false;
    };
    # wasi-libc with cooperative-thread (component-model threading) support.
    wasi-libc = {
      url = "github:WebAssembly/wasi-libc/c3a02dcd35cc0048a5ab6a30142b2df6349947ef";
      flake = false;
    };
  };

  # Nix must trust these settings to use the cache; pass --accept-flake-config.
  nixConfig = {
    extra-substituters = [ "https://kettlecorn.cachix.org" ];
    extra-trusted-public-keys = [ "kettlecorn.cachix.org-1:6Tw22UEqmvYwoL3jUrBlmhNoouT73qpmftfrzbJLnQw=" ];
  };

  outputs = { self, nixpkgs, flake-utils, crane, popcorn, otp, elixir, wasi-libc }:
    # nixpkgs no longer builds for x86_64-darwin; macOS is aarch64-darwin.
    flake-utils.lib.eachSystem [ "x86_64-linux" "aarch64-linux" "aarch64-darwin" ] (system:
      let
        pkgs = nixpkgs.legacyPackages.${system};
        lib = pkgs.lib;

        # Host tools also compile guest .beam files: match the guest's OTP
        # major release and exact Elixir version.
        elixirVersion = lib.fileContents "${elixir}/VERSION";
        beamPackages = pkgs.beamMinimal29Packages.overrideScope (final: prev: {
          elixir =
            assert lib.assertMsg (lib.versions.majorMinor elixirVersion == "1.20")
              "Elixir ${elixirVersion}: switch elixir_1_20 in flake.nix to its builder";
            prev.elixir_1_20.overrideAttrs (_: {
              version = elixirVersion;
              # The input's tree, as a fixed-output fetch: for the version
              # nixpkgs has, the derivation is nixpkgs' own (binary cache).
              src = pkgs.fetchFromGitHub {
                owner = "elixir-lang";
                repo = "elixir";
                inherit (elixir) rev;
                hash = elixir.narHash;
              };
            });
        });
        inherit (beamPackages) erlang;
        elixirPkg = beamPackages.elixir;
        launcherCargo = builtins.fromTOML (builtins.readFile ./rust/Cargo.toml);
        wasmtimeVersion = lib.removePrefix "=" launcherCargo.dependencies.wasmtime.version;
        wasmtimeSrc = pkgs.fetchFromGitHub {
          name = "wasmtime-${wasmtimeVersion}-source";
          owner = "bytecodealliance";
          repo = "wasmtime";
          tag = "v${wasmtimeVersion}";
          hash = "sha256-YV+VFvnkI3ifLbCvciEedDzXqdVnwSTDqrtHcsuvgBs=";
        };
        launcherPackages = if pkgs.stdenv.hostPlatform.isLinux then pkgs.pkgsStatic else pkgs;
        launcherBuild = launcherPackages.callPackage ./nix/launcher.nix {
          craneLib = crane.mkLib launcherPackages;
          inherit runtime;
        };
        launcher = launcherBuild.package;

        toolchain = pkgs.callPackage ./nix/toolchain.nix {
          inherit wasmtimeSrc;
          wasi-libc-src = wasi-libc;
        };
        openssl = pkgs.callPackage ./nix/openssl.nix { inherit toolchain; };
        otpWasi = pkgs.callPackage ./nix/otp.nix {
          inherit erlang toolchain openssl;
          otp-src = otp;
          popcorn-src = popcorn;
        };
        guestDeps = pkgs.callPackage ./nix/guest-deps.nix { inherit beamPackages; };
        toolPackages = pkgs.callPackage ./nix/tool-packages.nix {
          inherit erlang;
          elixir = elixirPkg;
          inherit hexTarball;
        };
        version = lib.fileContents ./host/VERSION;
        protocolVersion = lib.toInt (lib.fileContents ./host/PROTOCOL_VERSION);

        runtime = pkgs.callPackage ./nix/runtime.nix {
          manifest = {
            kettlecorn = version;
            protocol = protocolVersion;
            otp = otpWasi.version;
            elixir = elixirVersion;
            # Hosts need the manifest's imports, component-model async and threading.
            tested_with.wasmtime = wasmtimeVersion;
            platform = system;
          };
          inherit guestDeps toolPackages launcher;
          elixir = elixirPkg;
          otp = otpWasi;
          licenseSources = {
            kettlecorn.LICENSE = ./LICENSE;
            otp = { "LICENSE.txt" = "${otp}/LICENSE.txt"; LICENSES = "${otp}/LICENSES"; };
            elixir = { LICENSE = "${elixir}/LICENSE"; LICENSES = "${elixir}/LICENSES"; };
            popcorn.LICENSE = "${popcorn}/LICENSE";
            wasi-libc = lib.genAttrs [ "LICENSE" "LICENSE-APACHE" "LICENSE-APACHE-LLVM" "LICENSE-MIT" ]
              (file: "${wasi-libc}/${file}");
            compiler-rt."LICENSE.TXT" = "${toolchain.llvm.compiler-rt.src}/compiler-rt/LICENSE.TXT";
            # The WIT files the wasi:http bindings are generated from.
            wasi-http.LICENSE = "${wasmtimeSrc}/LICENSE";
            openssl."LICENSE.txt" = pkgs.runCommand "openssl-license" { } ''
              tar -xzf ${openssl.src} --strip-components=1 --wildcards '*/LICENSE.txt'
              cp LICENSE.txt $out
            '';
          };
        };

        hostChecks = pkgs.callPackage ./nix/host-tests.nix {
          inherit beamPackages runtime;
        };

        # `kettlecorn-run script.exs`, with the runtime and native launcher.
        kettlecorn-run = pkgs.runCommand "kettlecorn-run"
          {
            nativeBuildInputs = [ pkgs.makeWrapper ];
            meta.mainProgram = "kettlecorn-run";
          }
          ''
            makeWrapper ${runtime}/bin/kettlecorn-run $out/bin/kettlecorn-run \
              --prefix PATH : ${lib.makeBinPath (with pkgs; [ coreutils gnused ])}
          '';

        release = pkgs.callPackage ./nix/release.nix {
          inherit runtime version system;
        };

        hexTarball = pkgs.callPackage ./nix/hex-tarball.nix { };
        exampleBuilder = packages: members: packages.callPackage ./nix/rust-examples.nix {
          craneLib = crane.mkLib packages;
          inherit members;
        };
        exampleMembers = [ "curve-plugins" "escape-attempts" ];
        exampleBuilders =
          if pkgs.stdenv.hostPlatform.isLinux then
            {
              dynamic = exampleBuilder pkgs exampleMembers;
              device = exampleBuilder launcherPackages [ "device-monitor" ];
            }
          else
            let builder = exampleBuilder pkgs (exampleMembers ++ [ "device-monitor" ]);
            in { dynamic = builder; device = builder; };

        rust-device-monitor = launcherPackages.callPackage ./nix/rust-device-monitor.nix {
          inherit release;
          buildRustExample = exampleBuilders.device;
        };
        rust-curve-plugins = pkgs.callPackage ./nix/rust-curve-plugins.nix {
          inherit runtime hexTarball;
          buildRustExample = exampleBuilders.dynamic;
        };
        rust-escape-attempts = pkgs.callPackage ./nix/rust-escape-attempts.nix {
          inherit runtime;
          buildRustExample = exampleBuilders.dynamic;
        };

        versionsDoc = ./host/guides/development.md;
        versions = pkgs.callPackage ./nix/versions.nix {
          inherit erlang elixirVersion popcorn wasi-libc wasmtimeVersion openssl nixpkgs;
          toolVersions = toolPackages.versions;
          rustc = pkgs.rustc;
          otp = otpWasi;
          llvm = toolchain.llvm;
        };

        basePackages = with pkgs; [
          git
          just
          curl
          nixpkgs-fmt
          erlang
          elixirPkg
          python3
          rustc
          cargo
          rustfmt
          clippy
          pkg-config
        ] ++ lib.optionals pkgs.stdenv.hostPlatform.isLinux [
          # unshare, for `just release-smoke-offline`.
          util-linux
        ];

        devPackages = [
          beamPackages.elixir-ls
          pkgs.cachix
        ];

        env = {
          LANG = "C.UTF-8";
          ERL_AFLAGS = "-kernel shell_history enabled";
        } // lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
          PULSE_FIELD_LIBRARIES = lib.makeLibraryPath (with pkgs; [
            libglvnd
            libx11
            libxcursor
            libxi
            libxrandr
            libxkbcommon
            wayland
          ]);
        };

        shellHook = ''
          # Keep Mix/Hex state inside the project, so it matches this shell's
          # Elixir and OTP. `just deps` installs Hex.
          export MIX_HOME=$PWD/.nix-mix
          export HEX_HOME=$PWD/.nix-hex
          export PATH="$MIX_HOME/bin:$MIX_HOME/escripts:$PATH"
        '';

      in
      {
        packages = {
          default = runtime;
          inherit runtime kettlecorn-run guestDeps openssl versions release launcher rust-device-monitor rust-curve-plugins rust-escape-attempts;
          otp = otpWasi;
          inherit (toolchain) resourceDir sysroot compat cc;
        };

        apps = {
          default = flake-utils.lib.mkApp { drv = kettlecorn-run; };
          # `nix run .#iex`: an interactive IEx session in the sandbox.
          iex = flake-utils.lib.mkApp {
            drv = pkgs.writeShellScriptBin "kettlecorn-iex" ''
              exec ${lib.getExe kettlecorn-run} --iex "$@"
            '';
          };
        };

        checks.rust-device-monitor = rust-device-monitor;
        checks.rust-curve-plugins = rust-curve-plugins;
        checks.rust-escape-attempts = rust-escape-attempts;

        checks.protocol-version = pkgs.runCommand "kettlecorn-protocol-version" { } ''
          rust_version=$(sed -nE 's/^pub\(crate\) const VERSION: u32 = ([0-9]+);$/\1/p' ${./rust/src/protocol/mod.rs})
          if [ "$rust_version" != ${toString protocolVersion} ]; then
            printf 'host/PROTOCOL_VERSION is %s but Rust VERSION is %s\n' \
              ${toString protocolVersion} "''${rust_version:-missing}" >&2
            exit 1
          fi
          touch "$out"
        '';

        checks.host-tests = hostChecks.host-tests;
        checks.notebooks = hostChecks.notebooks;

        checks.launcher = launcherBuild.tests;

        checks.stdio = pkgs.runCommand "kettlecorn-stdio-tests"
          { nativeBuildInputs = [ pkgs.stdenv.cc pkgs.python3 erlang ]; }
          ''
            export HOME=$TMPDIR
            python3 ${./c}/test/stdio_test.py
            touch $out
          '';

        checks.docs-versions = pkgs.runCommand "kettlecorn-docs-versions" { } ''
          sed -n '/^<!-- versions/,/^<!-- \/versions -->/p' ${versionsDoc} > current.md
          if ! diff -u current.md ${versions}; then
            echo "The development guide's versions table is out of date: run just docs-versions" >&2
            exit 1
          fi
          touch $out
        '';

        checks.cli = pkgs.callPackage ./nix/cli-tests.nix {
          inherit kettlecorn-run runtime;
        };

        devShells = {
          ci = pkgs.mkShell {
            packages = basePackages;
            inherit env shellHook;
          };

          default = pkgs.mkShell {
            packages = basePackages ++ devPackages
              ++ pkgs.lib.optionals pkgs.stdenv.hostPlatform.isLinux
              (with pkgs; [ inotify-tools libnotify ])
              ++ pkgs.lib.optionals pkgs.stdenv.hostPlatform.isDarwin [ pkgs.terminal-notifier ];

            inherit env shellHook;
          };

        } // lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
          bench-compare =
            let
              otpArchive = pkgs.fetchurl {
                url = "https://builds.hex.pm/builds/otp/arm64/ubuntu-22.04/OTP-${otpWasi.version}.tar.gz";
                hash = "sha256-5uGyK6hU0WIrC8a6ZJQtOaSaQQJTGi4O7KzmxV7tyR0=";
              };
              elixirArchive = pkgs.fetchurl {
                url = "https://builds.hex.pm/builds/elixir/v${elixirVersion}-otp-${lib.versions.major otpWasi.version}.zip";
                hash = "sha256-9CTW8LtxCh1ImPJkXYrWyrP16rjXGEjA3aJXnTqOigY=";
              };
              kettlecornVersion = "0.5.0";
              kettlecornArchive = pkgs.fetchurl {
                url = "https://github.com/mjrusso/kettlecorn/releases/download/v${kettlecornVersion}/kettlecorn-runtime-${kettlecornVersion}-aarch64-linux.tar.gz";
                hash = "sha256-papTGTgDy5cExBFfRwZNdBuQSljddMdYH1IDMqhTTbg=";
              };
              guestDisk = pkgs.runCommand "unkernel-otp-${otpWasi.version}-elixir-${elixirVersion}-kettlecorn-${kettlecornVersion}.ext4"
                { nativeBuildInputs = with pkgs; [ unzip e2fsprogs jq ]; }
                ''
                  mkdir -p disk/{otp,elixir,kettlecorn}
                  mkdir -m 1777 disk/bench
                  tar xf ${otpArchive} -C disk/otp --strip-components=1
                  unzip -q ${elixirArchive} -d disk/elixir
                  tar xf ${kettlecornArchive} -C disk/kettlecorn --strip-components=1
                  jq -e --arg otp "${otpWasi.version}" --arg elixir "${elixirVersion}" '
                    if .otp == $otp and .elixir == $elixir then true
                    else error("Kettlecorn ARM64 release has OTP \(.otp) and Elixir \(.elixir), expected OTP \($otp) and Elixir \($elixir)")
                    end
                  ' disk/kettlecorn/manifest.json > /dev/null
                  (cd disk/otp && ./Install -cross -minimal /data/otp)
                  mke2fs -q -F -t ext4 -L kwdata -m 0 -d disk "$out" 384M
                '';
              unkernelVersion = "0.3.0-261211-8c60aa6";
              unkernelArchive = pkgs.fetchurl {
                url = "https://registry.npmjs.org/unkernel/-/unkernel-${unkernelVersion}.tgz";
                hash = "sha512-jT9F0JIsmmdXmi2217tgIWDaE5HtquEUkrlj8mhFLBdKhTqlXebkZUqVgoavG6YUThvKMOQB9dnZreEOrpn+8g==";
              };
              unkernel = pkgs.runCommand "unkernel-${unkernelVersion}" { } ''
                mkdir "$out"
                tar xf ${unkernelArchive} -C "$out" --strip-components=1
              '';
              debian = pkgs.fetchurl {
                name = "unkernel-${unkernelVersion}-debian.erofs";
                url = "https://github.com/pithings/unkernel/releases/download/v${unkernelVersion}/debian.erofs";
                hash = "sha256-FcgK/1CJv2y82ClkvOyvob6lCGqlJhcLy9SXS5R833g=";
              };
            in
            pkgs.mkShell {
              packages = [ erlang elixirPkg ] ++ (with pkgs; [ just nodejs_24 util-linux ]);
              KETTLECORN_BENCH_DISK = "${guestDisk}";
              KETTLECORN_BENCH_NESTED_VERSION = kettlecornVersion;
              KETTLECORN_BENCH_DISTRO = "${debian}";
              KETTLECORN_BENCH_SDK = "${unkernel}/dist/node.mjs";
              inherit env shellHook;
            };
        };
      });
}
