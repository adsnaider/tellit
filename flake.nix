{
  description = "Code review diff viewer and commenting tool for Jujutsu (jj)";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    flake-utils.url = "github:numtide/flake-utils";
    crane.url = "github:ipetkov/crane";
  };

  outputs = {
    self,
    nixpkgs,
    flake-utils,
    crane,
  }:
    flake-utils.lib.eachDefaultSystem (
      system: let
        pkgs = nixpkgs.legacyPackages.${system};
        inherit (pkgs) lib;
        craneLib = crane.mkLib pkgs;

        version = (builtins.fromTOML (builtins.readFile ./Cargo.toml)).workspace.package.version;

        # Must match the `wasm-bindgen` pin in `Cargo.toml` / `Cargo.lock`.
        wasmBindgenCli = pkgs.wasm-bindgen-cli_0_2_129;

        # List UI crate subpaths explicitly so local `dist/` and `.stage/`
        # directories never enter path-based evaluations.
        uiSrc = lib.fileset.toSource {
          root = ./.;
          fileset = lib.fileset.unions [
            ./Cargo.lock
            ./Cargo.toml
            ./crates/tellit-md/Cargo.toml
            ./crates/tellit-md-render/Cargo.toml
            ./crates/tellit-md-render/src
            ./crates/tellit-md-render/styles
            ./crates/tellit-md-types/Cargo.toml
            ./crates/tellit-md-ui/Cargo.toml
            ./crates/tellit-types/Cargo.toml
            ./crates/tellit-types/src
            ./crates/tellit-ui/Cargo.toml
            ./crates/tellit-ui/index.html
            ./crates/tellit-ui/styles.css
            ./crates/tellit-ui/public
            ./crates/tellit-ui/src
          ];
        };

        mdUiSrc = lib.fileset.toSource {
          root = ./.;
          fileset = lib.fileset.unions [
            ./Cargo.lock
            ./Cargo.toml
            ./crates/tellit-md/Cargo.toml
            ./crates/tellit-md-render/Cargo.toml
            ./crates/tellit-md-render/src
            ./crates/tellit-md-render/styles
            ./crates/tellit-md-types/Cargo.toml
            ./crates/tellit-md-types/src
            ./crates/tellit-md-ui/Cargo.toml
            ./crates/tellit-md-ui/index.html
            ./crates/tellit-md-ui/styles.css
            ./crates/tellit-md-ui/public
            ./crates/tellit-md-ui/src
            ./crates/tellit-types/Cargo.toml
            ./crates/tellit-ui/Cargo.toml
          ];
        };

        cliSrc = lib.fileset.toSource {
          root = ./.;
          fileset = lib.fileset.unions [
            ./Cargo.lock
            ./Cargo.toml
            ./build.rs
            ./src
            ./crates/tellit-md/Cargo.toml
            ./crates/tellit-md-render/Cargo.toml
            ./crates/tellit-md-types/Cargo.toml
            ./crates/tellit-md-ui/Cargo.toml
            ./crates/tellit-types/Cargo.toml
            ./crates/tellit-types/src
            ./crates/tellit-ui/Cargo.toml
          ];
        };

        mdCliSrc = lib.fileset.toSource {
          root = ./.;
          fileset = lib.fileset.unions [
            ./Cargo.lock
            ./Cargo.toml
            ./crates/tellit-md/Cargo.toml
            ./crates/tellit-md/build.rs
            ./crates/tellit-md/src
            ./crates/tellit-md-render/Cargo.toml
            ./crates/tellit-md-types/Cargo.toml
            ./crates/tellit-md-types/src
            ./crates/tellit-md-ui/Cargo.toml
            ./crates/tellit-types/Cargo.toml
            ./crates/tellit-ui/Cargo.toml
          ];
        };

        testSrc = lib.fileset.toSource {
          root = ./.;
          fileset = lib.fileset.unions [
            ./Cargo.lock
            ./Cargo.toml
            ./build.rs
            ./src
            ./tests
            ./crates/tellit-md/Cargo.toml
            ./crates/tellit-md/build.rs
            ./crates/tellit-md/src
            ./crates/tellit-md/tests
            ./crates/tellit-md-render/Cargo.toml
            ./crates/tellit-md-render/src
            ./crates/tellit-md-render/styles
            ./crates/tellit-md-types/Cargo.toml
            ./crates/tellit-md-types/src
            ./crates/tellit-md-ui/Cargo.toml
            ./crates/tellit-md-ui/src
            ./crates/tellit-types/Cargo.toml
            ./crates/tellit-types/src
            ./crates/tellit-ui/Cargo.toml
            ./crates/tellit-ui/src
          ];
        };

        # Share one vendored tree and dummy workspace across all Crane derivations.
        # `mkDummySrc` inspects `testSrc` at eval time for Cargo auto-target discovery
        # without depending on `.rs` file contents, so source edits keep dep caches warm.
        cargoVendorDir = craneLib.vendorCargoDeps {
          cargoLock = ./Cargo.lock;
        };

        dummySrc = craneLib.mkDummySrc {
          src = testSrc;
          cargoLock = ./Cargo.lock;
        };

        commonCargoArgs = {
          inherit version cargoVendorDir;
          cargoLock = ./Cargo.lock;
          strictDeps = true;
        };

        wasmCommonArgs =
          commonCargoArgs
          // {
            CARGO_BUILD_TARGET = "wasm32-unknown-unknown";
            nativeBuildInputs = [
              pkgs.lld
              pkgs.binaryen
            ];
          };

        # Share one wasm32 dependency build across both Trunk UI packages.
        wasm-ui-deps = craneLib.buildDepsOnly (
          wasmCommonArgs
          // {
            pname = "tellit-wasm-ui-deps";
            inherit dummySrc;
            cargoExtraArgs = "--locked -p tellit-ui -p tellit-md-ui";
            cargoCheckCommand = "true";
            doCheck = false;
          }
        );

        trunkCommonArgs = {
          cargoArtifacts = wasm-ui-deps;
          wasm-bindgen-cli = wasmBindgenCli;
          trunkIndexPath = "index.html";
          # Use env vars instead of `--offline`/`--locked` CLI flags because trunk 0.21+
          # takes optional bool values on those flags and misparses a trailing index path.
          TRUNK_OFFLINE = "true";
          TRUNK_BUILD_LOCKED = "true";
          TRUNK_BUILD_NO_SRI = "true";
          TRUNK_TOOLS_WASM_BINDGEN = wasmBindgenCli.version;
          postBuild = ''
            for wasm in ./dist/*_bg.wasm; do
              wasm-opt -Oz "$wasm" -o "$wasm.opt"
              mv "$wasm.opt" "$wasm"
            done
            mv ./dist ../..
            cd ../..
          '';
        };

        tellit-ui = craneLib.buildTrunkPackage (
          wasmCommonArgs
          // trunkCommonArgs
          // {
            pname = "tellit-ui";
            src = uiSrc;
            cargoExtraArgs = "--locked -p tellit-ui";
            # Cargo requires every workspace member to have at least one target file on disk.
            postPatch = ''
              mkdir -p src crates/tellit-md/src crates/tellit-md-types/src crates/tellit-md-ui/src
              touch src/main.rs crates/tellit-md/src/main.rs crates/tellit-md-types/src/lib.rs crates/tellit-md-ui/src/main.rs
            '';
            preBuild = ''
              export HOME="$TMPDIR"
              export CARGO_TARGET_DIR="$(realpath -m "''${CARGO_TARGET_DIR:-target}")"
              cd crates/tellit-ui
            '';
          }
        );

        tellit-md-ui = craneLib.buildTrunkPackage (
          wasmCommonArgs
          // trunkCommonArgs
          // {
            pname = "tellit-md-ui";
            src = mdUiSrc;
            cargoExtraArgs = "--locked -p tellit-md-ui";
            # Cargo requires every workspace member to have at least one target file on disk.
            postPatch = ''
              mkdir -p src crates/tellit-md/src crates/tellit-types/src crates/tellit-ui/src
              touch src/main.rs crates/tellit-md/src/main.rs crates/tellit-types/src/lib.rs crates/tellit-ui/src/main.rs
            '';
            preBuild = ''
              export HOME="$TMPDIR"
              export CARGO_TARGET_DIR="$(realpath -m "''${CARGO_TARGET_DIR:-target}")"
              cd crates/tellit-md-ui
            '';
          }
        );

        tellit-cli-deps = craneLib.buildDepsOnly (
          commonCargoArgs
          // {
            pname = "tellit-cli";
            inherit dummySrc;
            cargoExtraArgs = "--locked -p tellit-cli";
            cargoCheckCommand = "true";
            doCheck = false;
          }
        );

        tellit-cli = craneLib.buildPackage (
          commonCargoArgs
          // {
            pname = "tellit-cli";
            src = cliSrc;
            cargoArtifacts = tellit-cli-deps;
            cargoExtraArgs = "--locked -p tellit-cli";
            doCheck = false;
            # Cargo requires every workspace member to have at least one target file on disk.
            postPatch = ''
              mkdir -p crates/tellit-md/src crates/tellit-md-render/src crates/tellit-md-types/src crates/tellit-md-ui/src crates/tellit-ui/src
              touch crates/tellit-md/src/main.rs crates/tellit-md-render/src/lib.rs crates/tellit-md-types/src/lib.rs crates/tellit-md-ui/src/main.rs crates/tellit-ui/src/main.rs
            '';
          }
        );

        tellit-md-cli-deps = craneLib.buildDepsOnly (
          commonCargoArgs
          // {
            pname = "tellit-md-cli";
            inherit dummySrc;
            cargoExtraArgs = "--locked -p tellit-md";
            cargoCheckCommand = "true";
            doCheck = false;
          }
        );

        tellit-md-cli = craneLib.buildPackage (
          commonCargoArgs
          // {
            pname = "tellit-md-cli";
            src = mdCliSrc;
            cargoArtifacts = tellit-md-cli-deps;
            cargoExtraArgs = "--locked -p tellit-md";
            doCheck = false;
            # Cargo requires every workspace member to have at least one target file on disk.
            postPatch = ''
              mkdir -p src crates/tellit-md-render/src crates/tellit-md-ui/src crates/tellit-types/src crates/tellit-ui/src
              touch src/main.rs crates/tellit-md-render/src/lib.rs crates/tellit-md-ui/src/main.rs crates/tellit-types/src/lib.rs crates/tellit-ui/src/main.rs
            '';
          }
        );

        # Wrap the CLI binaries with their UI store paths so UI edits never rebuild the CLIs.
        tellit =
          pkgs.runCommandLocal "tellit-${version}" {
            pname = "tellit";
            inherit version;
            nativeBuildInputs = [
              pkgs.makeBinaryWrapper
            ];
            meta.mainProgram = "tellit";
          } ''
            makeBinaryWrapper ${tellit-cli}/bin/tellit $out/bin/tellit \
              --inherit-argv0 \
              --set-default TELLIT_WEB_DIR ${tellit-ui}
            install -Dm644 ${./skills/tellit/SKILL.md} $out/share/tellit/skills/tellit/SKILL.md
          '';

        tellit-md =
          pkgs.runCommandLocal "tellit-md-${version}" {
            pname = "tellit-md";
            inherit version;
            nativeBuildInputs = [
              pkgs.makeBinaryWrapper
            ];
            meta.mainProgram = "tellit-md";
          } ''
            makeBinaryWrapper ${tellit-md-cli}/bin/tellit-md $out/bin/tellit-md \
              --inherit-argv0 \
              --set-default TELLIT_MD_WEB_DIR ${tellit-md-ui}
          '';

        # Separate workspace + dev-dependency cache so `nix build` skips dev-dependencies
        # while `nix flake check` reuses cached test artifacts.
        tellit-test-deps = craneLib.buildDepsOnly (
          commonCargoArgs
          // {
            pname = "tellit-tests";
            inherit dummySrc;
            cargoExtraArgs = "--locked --workspace";
            cargoCheckCommand = "true";
          }
        );
      in {
        packages = {
          inherit tellit tellit-ui tellit-md tellit-md-ui;
          default = tellit;
        };

        checks = {
          inherit tellit tellit-md;
          tellit-tests = craneLib.cargoTest (
            commonCargoArgs
            // {
              pname = "tellit-tests";
              src = testSrc;
              cargoArtifacts = tellit-test-deps;
              cargoExtraArgs = "--locked --workspace";
              nativeBuildInputs = [
                pkgs.git
                pkgs.jujutsu
              ];
              preConfigure = ''
                export HOME="$TMPDIR"
              '';
            }
          );
        };

        devShells.default = pkgs.mkShell {
          packages = [
            pkgs.cargo
            pkgs.rustc
            pkgs.rustfmt
            pkgs.rust-analyzer
            pkgs.clippy
            pkgs.trunk
            wasmBindgenCli
            pkgs.lld
            pkgs.binaryen
            pkgs.dprint
          ];
        };
      }
    )
    // {
      homeModules.default = {
        config,
        lib,
        pkgs,
        ...
      }: let
        tellitPkg = self.packages.${pkgs.stdenv.hostPlatform.system}.tellit;
        tellitMdPkg = self.packages.${pkgs.stdenv.hostPlatform.system}.tellit-md;
      in {
        home.packages = [
          tellitPkg
          tellitMdPkg
        ];
        skills = lib.mkIf (config ? skills) {
          tellit = "${tellitPkg}/share/tellit/skills/tellit";
        };
      };
    };
}
