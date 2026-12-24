{
  description = "chaz - AI agent orchestrator for Matrix.";

  nixConfig = {
    extra-substituters = ["https://cache.eidetica.dev"];
    extra-trusted-public-keys = ["cache.eidetica.dev-1:eND5gRJlbnool3ZLCWT2H8kkygWS8JcsU76HYXbWPBI="];
  };

  inputs = {
    nixpkgs.url = "github:nixos/nixpkgs/nixos-unstable";

    crane.url = "github:ipetkov/crane";

    fenix = {
      url = "github:nix-community/fenix";
      inputs.nixpkgs.follows = "nixpkgs";
      inputs.rust-analyzer-src.follows = "";
    };

    flake-parts = {
      url = "github:hercules-ci/flake-parts";
      inputs.nixpkgs-lib.follows = "nixpkgs";
    };

    treefmt-nix = {
      url = "github:numtide/treefmt-nix";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs = inputs @ {flake-parts, ...}:
    flake-parts.lib.mkFlake {inherit inputs;} {
      imports = [
        inputs.flake-parts.flakeModules.easyOverlay
        inputs.treefmt-nix.flakeModule
      ];

      flake = {
        homeManagerModules.default = import ./nix/home-manager.nix;
      };

      systems = [
        "aarch64-linux"
        "x86_64-linux"
        "aarch64-darwin"
      ];

      perSystem = {
        config,
        system,
        pkgs,
        lib,
        ...
      }: let
        # Latest stable Rust toolchain.
        fenixStable = inputs.fenix.packages.${system}.stable;
        rustSrc = fenixStable.rust-src;
        toolChain = fenixStable.completeToolchain;

        # Use the toolchain with the crane helper functions
        craneLib = (inputs.crane.mkLib pkgs).overrideToolchain toolChain;

        # Keep the persisted-session compatibility fixture alongside Rust/Cargo
        # sources; cleanCargoSource would otherwise drop its `.snap` extension.
        src = lib.cleanSourceWith {
          src = craneLib.path ./.;
          filter = path: type:
            (lib.hasSuffix ".snap" path) || (craneLib.filterCargoSources path type);
        };

        # Common arguments
        commonArgs = {
          inherit src;
          strictDeps = true;
          nativeBuildInputs = with pkgs; [
            pkg-config
          ];
          buildInputs = with pkgs; [
            openssl
            sqlite
          ];
          # Test binaries link openssl dynamically; checkPhase runs them in the
          # build sandbox where they need libssl on LD_LIBRARY_PATH at runtime.
          LD_LIBRARY_PATH = lib.makeLibraryPath [pkgs.openssl];
        };

        # Use mold only on Linux; Darwin keeps the platform linker.
        linkedArgs =
          commonArgs
          // lib.optionalAttrs pkgs.stdenv.isLinux {
            nativeBuildInputs = commonArgs.nativeBuildInputs ++ [pkgs.mold];
            RUSTFLAGS = "-C link-arg=-fuse-ld=mold";
          };

        releaseArgs = linkedArgs // {CARGO_PROFILE = "release";};
        debugArgs =
          linkedArgs
          // {
            CARGO_PROFILE = "dev";
            # These checks need unoptimized code, not multi-GiB debug symbols.
            CARGO_PROFILE_DEV_DEBUG = "0";
          };
        # Release consumers need compiled dependencies; dev checks cache metadata separately.
        releaseArtifacts = craneLib.buildDepsOnly (releaseArgs // {cargoCheckCommand = "true";});
        releaseBuildArgs = releaseArgs // {cargoArtifacts = releaseArtifacts;};
        # Clippy and rustdoc use dependency metadata, not linked debug binaries.
        debugArtifacts = craneLib.buildDepsOnly (debugArgs
          // {
            cargoCheckExtraArgs = "--all-targets";
            cargoBuildCommand = "true";
            doCheck = false;
          });
        debugBuildArgs = debugArgs // {cargoArtifacts = debugArtifacts;};

        # Test-only extras: subprocess tests spawn python3, and tests that
        # touch $HOME need it to point at a writable path inside the sandbox.
        testEnv = {
          # matrix-sdk builds a TLS client even for loopback HTTP mock tests.
          SSL_CERT_FILE = "${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt";
          preCheck = ''
            export HOME=$TMPDIR
          '';
        };

        # Build the binary. Tests run separately via the `test` check.
        chaz-unwrapped = craneLib.buildPackage (releaseBuildArgs // {doCheck = false;});

        # Wrap chaz to include aichat in PATH
        chaz =
          pkgs.runCommand chaz-unwrapped.name {
            inherit (chaz-unwrapped) pname version;
            nativeBuildInputs = [pkgs.makeWrapper];
            meta.mainProgram = "chaz";
          } ''
            mkdir -p $out/bin
            cp ${chaz-unwrapped}/bin/chaz $out/bin
            wrapProgram $out/bin/chaz \
              --prefix PATH : ${lib.makeBinPath [pkgs.aichat]} \
              --prefix LD_LIBRARY_PATH : ${lib.makeLibraryPath [pkgs.openssl]}
          '';

        # The standalone Discord gateway (separate crate, same workspace build).
        # Wrapped like chaz so it shares the backend toolchain (aichat) on PATH.
        chaz-discord =
          pkgs.runCommand "chaz-discord" {
            inherit (chaz-unwrapped) version;
            pname = "chaz-discord";
            nativeBuildInputs = [pkgs.makeWrapper];
            meta.mainProgram = "chaz-discord";
          } ''
            mkdir -p $out/bin
            cp ${chaz-unwrapped}/bin/chaz-discord $out/bin
            wrapProgram $out/bin/chaz-discord \
              --prefix PATH : ${lib.makeBinPath [pkgs.aichat]} \
              --prefix LD_LIBRARY_PATH : ${lib.makeLibraryPath [pkgs.openssl]}
          '';

        # The standalone Matrix gateway (separate crate, same workspace build).
        # Wrapped like chaz so it shares the backend toolchain (aichat) on PATH.
        chaz-matrix =
          pkgs.runCommand "chaz-matrix" {
            inherit (chaz-unwrapped) version;
            pname = "chaz-matrix";
            nativeBuildInputs = [pkgs.makeWrapper];
            meta.mainProgram = "chaz-matrix";
          } ''
            mkdir -p $out/bin
            cp ${chaz-unwrapped}/bin/chaz-matrix $out/bin
            wrapProgram $out/bin/chaz-matrix \
              --prefix PATH : ${lib.makeBinPath [pkgs.aichat]} \
              --prefix LD_LIBRARY_PATH : ${lib.makeLibraryPath [pkgs.openssl]}
          '';

        # Lint packages
        chaz-clippy = craneLib.cargoClippy (debugBuildArgs
          // {
            cargoClippyExtraArgs = "--all-targets -- --deny warnings";
            doInstallCargoArtifacts = false;
          });

        chaz-doc = craneLib.cargoDoc (debugBuildArgs // {doInstallCargoArtifacts = false;});

        # Unoptimized tests overflow the stack. Use lighter optimization for
        # workspace crates only: keep the cached release dependencies and leave
        # shipped binaries alone. All three Cargo invocations must agree.
        testBuildArgs =
          releaseBuildArgs
          // {
            preConfigure = ''
              mkdir -p .cargo
              cat >> .cargo/config.toml <<'EOF'
              [profile.release.package]
              chaz = { opt-level = 1 }
              chaz-core = { opt-level = 1 }
              chaz-memory-store = { opt-level = 1 }
              chaz-matrix-bridge = { opt-level = 1 }
              chaz-discord-bridge = { opt-level = 1 }
              EOF
            '';
          };

        # Share compilation with the optional portable nextest archive.
        chaz-test-artifacts = craneLib.mkCargoDerivation (testBuildArgs
          // {
            pnameSuffix = "-test-artifacts";
            buildPhaseCargoCommand = "cargoWithProfile test --locked --workspace --no-run";
          });

        # Only filtered local runs need the portable archive. Reuse the compiled
        # tests, and do not install another Cargo target cache alongside the bundle.
        chaz-test-archive = craneLib.mkCargoDerivation (testBuildArgs
          // {
            pnameSuffix = "-test-archive";
            cargoArtifacts = chaz-test-artifacts;
            doInstallCargoArtifacts = false;
            nativeBuildInputs = releaseBuildArgs.nativeBuildInputs ++ [pkgs.cargo-nextest];
            buildPhaseCargoCommand = ''
              cargo nextest archive --locked --workspace \
                ''${CARGO_PROFILE:+--cargo-profile "$CARGO_PROFILE"} \
                --archive-file archive.tar.zst
            '';
            installPhaseCommand = ''
              mkdir -p $out
              cp archive.tar.zst $out/
            '';
          });

        # Keep Cargo's full-suite execution (including doctests).
        chaz-test = craneLib.cargoTest (testBuildArgs
          // testEnv
          // {
            cargoArtifacts = chaz-test-artifacts;
            nativeBuildInputs = releaseBuildArgs.nativeBuildInputs ++ [pkgs.python3];
            # The compile step owns reusable artifacts; this check has no consumers.
            doInstallCargoArtifacts = false;
          });

        chaz-test-runner = pkgs.writeShellApplication {
          name = "chaz-test-runner";
          runtimeInputs = [pkgs.cargo-nextest pkgs.python3 pkgs.coreutils];
          text = ''
            if [[ ! -f ./Cargo.toml ]]; then
              echo "Run nix run .#test from the Chaz workspace root." >&2
              exit 1
            fi
            # Match the check's writable HOME without touching the developer's home.
            test_home=$(mktemp -d)
            trap 'rm -rf "$test_home"' EXIT
            export HOME="$test_home"
            export LD_LIBRARY_PATH="${commonArgs.LD_LIBRARY_PATH}''${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
            export SSL_CERT_FILE="${testEnv.SSL_CERT_FILE}"
            cargo-nextest nextest run \
              --archive-file ${chaz-test-archive}/archive.tar.zst \
              --workspace-remap "$PWD" \
              --no-fail-fast \
              "$@"
          '';
        };

        # Pre-built instrumented deps for coverage (separate cache from ordinary builds).
        coverageArtifacts = craneLib.mkCargoDerivation (commonArgs
          // {
            pname = "chaz-coverage-deps";
            cargoArtifacts = null;
            buildPhaseCargoCommand = "cargo tarpaulin --no-run --engine llvm";
            nativeBuildInputs = commonArgs.nativeBuildInputs or [] ++ [pkgs.cargo-tarpaulin];
            doInstallCargoArtifacts = true;
          });

        # Coverage build using cargo-tarpaulin with the llvm engine.
        # Outputs lcov.info into $out (`nix build .#coverage.default -o coverage-result`).
        # HTML output is intentionally omitted here (it's ~100MB per build); use `just coverage` for local HTML.
        chaz-coverage = craneLib.cargoTarpaulin (commonArgs
          // testEnv
          // {
            pname = "chaz-coverage";
            cargoArtifacts = coverageArtifacts;
            # Since 0.37.4, the LLVM timeout covers a whole test binary, not one test.
            # Allow the instrumented core suite (~8 minutes on 8 threads) to finish.
            # Match the coverage runner's parallelism even on larger local machines.
            cargoTarpaulinExtraArgs = "--workspace --skip-clean --output-dir $out --out lcov --engine llvm --timeout 900 --exclude-files target/* --exclude-files target-test/* -- --test-threads=8";
            nativeBuildInputs = commonArgs.nativeBuildInputs ++ [pkgs.python3 pkgs.cargo-tarpaulin];
            # Skip installing the post-coverage cargo cache (~1.8GB tarball that nothing reuses).
            doInstallCargoArtifacts = false;
          });

        chaz-deny = craneLib.mkCargoDerivation (commonArgs
          // {
            cargoArtifacts = null;
            doInstallCargoArtifacts = false;
            pnameSuffix = "-deny";
            buildPhaseCargoCommand = "cargo deny --config .config/deny.toml check";
            nativeBuildInputs = commonArgs.nativeBuildInputs ++ [pkgs.cargo-deny];
            # cargo-deny needs the full source for config
            src = ./.;
          });

        # Small offline checks of the actual CI coverage and publish boundaries.
        chaz-ci-policy =
          pkgs.runCommand "chaz-ci-policy" {
            nativeBuildInputs = [(pkgs.python3.withPackages (ps: [ps.pyyaml]))];
          } ''
            cp -r ${./.github} .github
            export PYTHONDONTWRITEBYTECODE=1
            python3 -m unittest discover -s .github/scripts -p 'test_*.py'
            touch $out
          '';

        # Helper to create aggregate packages
        mkAggregate = name: packages:
          pkgs.symlinkJoin {
            inherit name;
            paths = builtins.attrValues packages;
          };

        lintDefaults = {
          inherit chaz-clippy;
        };

        lintAll =
          lintDefaults
          // {
            inherit chaz-deny;
          };
      in {
        # Hierarchical package structure via legacyPackages
        legacyPackages = {
          # Lint group
          lint =
            lintAll
            // {
              default = mkAggregate "lint" lintDefaults;
              all = mkAggregate "lint-all" lintAll;
            };

          # Test group
          test = {
            default = chaz-test;
            deps = releaseArtifacts;
            dev-deps = debugArtifacts;
            artifacts = chaz-test-artifacts;
            archive = chaz-test-archive;
          };

          # Doc group
          doc = {
            default = chaz-doc;
          };

          # Coverage group — nix build .#coverage.default produces lcov.info + tarpaulin-report.html in $out
          coverage = {
            default = chaz-coverage;
          };

          # Main package
          chaz = {
            bin = chaz;
            unwrapped = chaz-unwrapped;
          };

          # Standalone Discord gateway
          chaz-discord = {
            bin = chaz-discord;
          };

          # Standalone Matrix gateway
          chaz-matrix = {
            bin = chaz-matrix;
          };

          default = chaz;
        };

        packages = {
          inherit chaz chaz-unwrapped chaz-discord chaz-matrix;
          default = chaz;
        };

        # CI checks — run during `nix flake check`
        checks = {
          build = chaz-unwrapped;
          # Include the default wrapper in the same local build graph.
          wrapped = config.packages.default;
          test = chaz-test;
          lint = mkAggregate "lint" lintDefaults;
          doc = chaz-doc;
          ci-policy = chaz-ci-policy;
        };

        # Formatting via treefmt
        treefmt = {
          projectRootFile = "flake.nix";
          programs = {
            alejandra.enable = true;
            prettier.enable = true;
            rustfmt.enable = true;
          };
        };

        apps = {
          test = {
            type = "app";
            program = "${chaz-test-runner}/bin/chaz-test-runner";
          };
          default = {
            type = "app";
            program = "${chaz}/bin/chaz";
          };
          chaz-discord = {
            type = "app";
            program = "${chaz-discord}/bin/chaz-discord";
          };
          chaz-matrix = {
            type = "app";
            program = "${chaz-matrix}/bin/chaz-matrix";
          };
        };

        # Overlay for downstream consumers
        overlayAttrs = {
          inherit (config.packages) chaz;
        };

        devShells.default = pkgs.mkShell {
          name = "chaz";
          shellHook = ''
            echo ---------------------
            just --list
            echo ---------------------
          '';

          inputsFrom = [
            chaz-unwrapped
            chaz-clippy
          ];

          nativeBuildInputs = with pkgs; [
            alejandra
            cargo-deny
            cargo-nextest
            cargo-tarpaulin
            deadnix
            git-cliff
            just
            mdbook
            prettier
            nix-fast-build
            statix
            config.treefmt.build.wrapper
          ];

          RUST_SRC_PATH = "${rustSrc}/lib/rustlib/src/rust/library";

          # Ensure dynamically-linked test binaries can find openssl at runtime.
          # inputsFrom provides headers/pkg-config for compilation but not LD_LIBRARY_PATH.
          LD_LIBRARY_PATH = lib.makeLibraryPath [pkgs.openssl];
        };

        # Everything `dev/matrix-e2e/run.sh` needs to stand up a throwaway
        # homeserver. Kept out of the default shell because Synapse is a large
        # closure and nothing else in the repo wants it.
        devShells.e2e = pkgs.mkShell {
          name = "chaz-e2e";
          nativeBuildInputs = with pkgs; [
            curl
            jq
            sqlite
            matrix-synapse
            uv
            (python3.withPackages (ps: [ps.pyyaml]))
          ];

          # The chaz binaries are dynamically linked against openssl with no
          # RUNPATH. Locally this shell is entered from inside the default one,
          # which supplies the path; CI enters the two as siblings, and without
          # this the loader falls back to whatever the host happens to have.
          LD_LIBRARY_PATH = lib.makeLibraryPath [pkgs.openssl];
        };
      };
    };
}
