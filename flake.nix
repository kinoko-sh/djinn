{
  description = "Djinn — Alakir-native agent sessions (Slack + Elm-Wasm DOs + ephemeral Nix Job runner)";

  inputs = {
    alakir.url = "github:kinoko-sh/alakir";
    nixpkgs.follows = "alakir/nixpkgs";
    crane.follows = "alakir/crane";
    rust-overlay.follows = "alakir/rust-overlay";
  };

  outputs =
    {
      self,
      nixpkgs,
      crane,
      rust-overlay,
      alakir,
    }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
        "aarch64-darwin"
        "x86_64-darwin"
      ];
      forAllSystems =
        f:
        nixpkgs.lib.genAttrs systems (
          system:
          f (
            import nixpkgs {
              inherit system;
              overlays = [ (import rust-overlay) ];
              config.allowUnfree = true;
            }
          )
        );
      ak = alakir.lib.alakir;

      mkEnv =
        pkgs:
        let
          rustToolchain = pkgs.rust-bin.stable.latest.default.override {
            targets = [ "wasm32-unknown-unknown" ];
          };
          craneLib = (crane.mkLib pkgs).overrideToolchain (_: rustToolchain);

          htmlFilter = path: _type: builtins.match ".*\\.html$" path != null;
          rawSrc = pkgs.lib.cleanSourceWith {
            src = ./.;
            filter = path: type: (htmlFilter path type) || (craneLib.filterCargoSources path type);
          };
          rawDummySrc = craneLib.mkDummySrc { src = rawSrc; };

          # Patch relative ../alakir path inside Cargo.toml to the pinned flake input (zero IFD).
          patchSrc =
            name: base:
            pkgs.runCommand name { } ''
              cp -r ${base} $out
              chmod -R u+w $out
              mkdir -p $out/.vendor-alakir
              cp -r ${alakir}/crates/alakir-sdk $out/.vendor-alakir/alakir-sdk
              chmod -R u+w $out/.vendor-alakir/alakir-sdk
              substituteInPlace $out/.vendor-alakir/alakir-sdk/Cargo.toml \
                --replace-fail 'version.workspace = true' 'version = "0.1.0"' \
                --replace-fail 'edition.workspace = true' 'edition = "2024"' \
                --replace-fail 'license.workspace = true' 'license = "MIT"'
              substituteInPlace $out/Cargo.toml \
                --replace-fail '../alakir/crates/alakir-sdk' '.vendor-alakir/alakir-sdk'
            '';

          src = patchSrc "djinn-src" rawSrc;
          dummySrc = patchSrc "djinn-dummy-src" rawDummySrc;

          cargoVendorDir = craneLib.vendorCargoDeps {
            cargoLock = ./Cargo.lock;
          };

          commonArgs = {
            pname = "djinn";
            version = "0.1.0";
            inherit src dummySrc cargoVendorDir;
            strictDeps = true;
          };

          cargoArtifacts = craneLib.buildDepsOnly commonArgs;

          djinn-worker-wasm = craneLib.buildPackage (
            commonArgs
            // {
              pname = "djinn-worker";
              cargoExtraArgs = "-p djinn-worker --target wasm32-unknown-unknown";
              doCheck = false;
              installPhaseCommand = ''
                mkdir -p $out/lib
                cp target/wasm32-unknown-unknown/release/djinn_worker.wasm $out/lib/djinn_worker.wasm
              '';
            }
          );

          djinn-runner-bin = craneLib.buildPackage (
            commonArgs
            // {
              pname = "djinn-runner";
              inherit cargoArtifacts;
              cargoExtraArgs = "-p djinn-runner";
            }
          );

          runnerRuntimeDeps =
            [
              pkgs.git
              pkgs.gh
              pkgs.ripgrep
              pkgs.fd
              pkgs.jq
              pkgs.cacert
              pkgs.coreutils
              pkgs.bash
            ]
            ++ pkgs.lib.optionals (pkgs ? claude-code) [ pkgs.claude-code ];

          djinn-runner = pkgs.symlinkJoin {
            name = "djinn-runner";
            paths = [ djinn-runner-bin ];
            nativeBuildInputs = [ pkgs.makeWrapper ];
            postBuild = ''
              wrapProgram $out/bin/djinn-runner \
                --prefix PATH : ${pkgs.lib.makeBinPath runnerRuntimeDeps}
            '';
          };

          appSpec = ak.mkApp {
            databases.djinn = ak.mkDatabase { };

            auth_realms.djinn = ak.mkAuthRealm {
              signup = {
                kind = "invite_only";
              };
              passkeys = true;
              require_uv = true;
            };

            workers.djinn = ak.mkWorker {
              wasm_path = "${djinn-worker-wasm}/lib/djinn_worker.wasm";
              routes = [
                {
                  host = "djinn.dziban.net";
                  path_prefix = "/";
                  auth = {
                    realm = "djinn";
                    mode = "required";
                  };
                }
                {
                  host = "djinn.dziban.net";
                  path_prefix = "/api";
                  auth = {
                    realm = "djinn";
                    mode = "optional";
                  };
                }
                {
                  host = "djinn.dziban.net";
                  path_prefix = "/pages";
                  auth = {
                    realm = "djinn";
                    mode = "optional";
                  };
                }
                {
                  host = "djinn.dziban.net";
                  path_prefix = "/healthz";
                  auth = {
                    realm = "djinn";
                    mode = "public";
                  };
                }
                {
                  host = "djinn.dziban.net";
                  path_prefix = "/slack";
                  auth = {
                    realm = "djinn";
                    mode = "public";
                  };
                }
                {
                  host = "djinn.dziban.net";
                  path_prefix = "/hooks";
                  auth = {
                    realm = "djinn";
                    mode = "public";
                  };
                }
              ];
              do_classes = [
                (ak.mkDo { name = "Session"; })
                (ak.mkDo { name = "Index"; })
                (ak.mkDo { name = "Catalog"; })
                (ak.mkDo { name = "Scheduler"; })
              ];
              env = {
                DJINN_WORKER_NAME = "djinn";
                DJINN_RUNNER_JOB = "djinn-runner";
                DJINN_HARNESS = "claude";
                DJINN_DB_NAME = "djinn";
              };
              secret_env = {
                SLACK_SIGNING_SECRET = "djinn/slack_signing_secret";
                SLACK_BOT_TOKEN = "djinn/slack_bot_token";
                ALAKIR_API_TOKEN = "djinn/alakir_api_token";
              };
              capabilities = {
                secrets = [
                  "djinn/slack_signing_secret"
                  "djinn/slack_bot_token"
                  "djinn/alakir_api_token"
                ];
                databases = [ "djinn" ];
                cas = [
                  "read"
                  "write"
                ];
                dos = [
                  {
                    worker = "djinn";
                    class = "Session";
                    ops = [
                      "call"
                      "cast"
                    ];
                  }
                  {
                    worker = "djinn";
                    class = "Index";
                    ops = [
                      "call"
                      "cast"
                    ];
                  }
                  {
                    worker = "djinn";
                    class = "Catalog";
                    ops = [
                      "call"
                      "cast"
                    ];
                  }
                  {
                    worker = "djinn";
                    class = "Scheduler";
                    ops = [
                      "call"
                      "cast"
                    ];
                  }
                ];
                jobs = [ "djinn-runner" ];
                egress = [
                  "slack.com"
                  "files.slack.com"
                ];
              };
            };

            jobs.djinn-runner = ak.mkJob {
              package = djinn-runner;
              exec = [ "bin/djinn-runner" ];
              resources = {
                memory_mb = 2048;
                cpu_millicores = 1000;
              };
              max_retries = 0;
              secret_env = {
                CLAUDE_CODE_OAUTH_TOKEN = "djinn/claude_code_oauth_token";
              };
              capabilities = {
                secrets = [ "djinn/claude_code_oauth_token" ];
                cas = [
                  "read"
                  "write"
                ];
                dos = [
                  {
                    worker = "djinn";
                    class = "Session";
                    ops = [
                      "call"
                      "cast"
                    ];
                  }
                  {
                    worker = "djinn";
                    class = "Catalog";
                    ops = [ "call" ];
                  }
                  {
                    worker = "djinn";
                    class = "Scheduler";
                    ops = [ "call" ];
                  }
                ];
                leases = [ "djinn/*" ];
              };
            };
          };

          appSpecJson = pkgs.writeText "djinn-app.json" (builtins.toJSON appSpec);

          djinn-deploy = pkgs.writeShellApplication {
            name = "djinn-deploy";
            runtimeInputs = [
              alakir.packages.${pkgs.system}.default
              pkgs.curl
            ];
            text = ''
              set -euo pipefail
              API="''${ALAKIR_API:-127.0.0.1:7400}"
              HEALTH="''${HEALTH_URL:-https://djinn.dziban.net/healthz}"

              echo "==> Deploying djinn app bundle (${appSpecJson}) to $API"
              alakir deploy "${appSpecJson}" --api "$API" --wait

              echo "==> Verifying $HEALTH"
              curl -fsS --retry 10 --retry-delay 1 --retry-all-errors "$HEALTH"
              echo ""
            '';
          };
        in
        {
          inherit
            craneLib
            commonArgs
            cargoArtifacts
            djinn-worker-wasm
            djinn-runner
            djinn-deploy
            appSpec
            ;
        };
    in
    {
      packages = forAllSystems (
        pkgs:
        let
          e = mkEnv pkgs;
        in
        {
          inherit (e) djinn-worker-wasm djinn-runner djinn-deploy;
          default = e.djinn-runner;
        }
      );

      checks = forAllSystems (
        pkgs:
        let
          e = mkEnv pkgs;
        in
        {
          fmt = e.craneLib.cargoFmt {
            pname = "djinn";
            version = "0.1.0";
            src = e.commonArgs.src;
          };
          clippy = e.craneLib.cargoClippy (
            e.commonArgs
            // {
              cargoArtifacts = e.cargoArtifacts;
              cargoClippyExtraArgs = "--workspace --all-targets -- -D warnings";
            }
          );
          tests = e.craneLib.cargoTest (
            e.commonArgs
            // {
              cargoArtifacts = e.cargoArtifacts;
            }
          );
          worker-wasm = e.djinn-worker-wasm;
          runner = e.djinn-runner;
          deploy = e.djinn-deploy;
        }
      );

      # Deploy manually with: `alakir deploy .#alakir.<system>.default`
      alakir = forAllSystems (pkgs: {
        default = (mkEnv pkgs).appSpec;
      });

      # Alakir CI post-build CD effect: auto-deploys `djinn` to the cluster on pushes to `main`.
      alakirCi.effects = [
        {
          name = "deploy-djinn";
          only_ref = "refs/heads/main";
          needs = [
            "checks.x86_64-linux.fmt"
            "checks.x86_64-linux.clippy"
            "checks.x86_64-linux.tests"
            "checks.x86_64-linux.worker-wasm"
            "checks.x86_64-linux.runner"
            "checks.x86_64-linux.deploy"
          ];
          store_path = "checks.x86_64-linux.deploy";
          exec = [ "bin/djinn-deploy" ];
          env = {
            ALAKIR_API = "127.0.0.1:7400";
            HEALTH_URL = "https://djinn.dziban.net/healthz";
          };
          secret_env = {
            ALAKIR_TOKEN = "djinn/alakir_api_token";
          };
          placement = { };
          system = "x86_64-linux";
          concurrency_group = "deploy-djinn";
        }
      ];
    };
}
