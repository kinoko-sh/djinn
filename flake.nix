{
  description = "Djinn — Alakir-native agent sessions (Slack + Elm-Wasm DOs + ephemeral Nix Job runner)";

  inputs = {
    alakir.url = "github:kinoko-sh/alakir";
  };

  outputs =
    { self, alakir }:
    alakir.mkFlake {
      inherit self;
      src = ./.;
      pname = "djinn";
      allowUnfree = true;

      rust = {
        extraFiles = [ ".*\\.html$" ];
        vendorAlakirSdk = true;
        wasm.djinn-worker = { };
        bins.djinn-runner = {
          runtimeDeps =
            pkgs:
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
        };
      };

      # Deploy prod (default) or any preview env: `alakir deploy --env pr-42`
      env =
        { name, build, ... }:
        let
          isProd = name == "prod";
          prefix = if isProd then "djinn" else "djinn-${name}";
          domain = if isProd then "djinn.dziban.net" else "${name}.djinn.dziban.net";
        in
        {
          app = "djinn";
          environment = name;

          databases.${prefix} = { };

          workers.${prefix} = {
            wasm = build.djinn-worker;
            routes = [ domain ];
            env.DJINN_HARNESS = "claude";
            secrets = {
              SLACK_SIGNING_SECRET = "${prefix}/slack_signing_secret";
              SLACK_BOT_TOKEN = "${prefix}/slack_bot_token";
              ALAKIR_API_TOKEN = "${prefix}/alakir_api_token";
            };
            databases.main = prefix;
            jobs.runner = "${prefix}-runner";
            dos = [
              "Session"
              "Index"
              "Catalog"
              "Scheduler"
            ];
            cas = [
              "read"
              "write"
            ];
            egress = [
              "slack.com"
              "files.slack.com"
            ];
          };

          jobs."${prefix}-runner" = {
            package = build.djinn-runner;
            resources = {
              memory_mb = 2048;
              cpu_millicores = 1000;
            };
            max_retries = 0;
            env.DJINN_PUBLIC_URL = "https://${domain}";
            secrets.CLAUDE_CODE_OAUTH_TOKEN = "${prefix}/claude_code_oauth_token";
            cas = [
              "read"
              "write"
            ];
            dos = [
              "${prefix}/Session"
              "${prefix}/Catalog:call"
              "${prefix}/Scheduler:call"
            ];
            leases = [ "${prefix}/*" ];
          };
        };

      ci.deploy = {
        name = "deploy-djinn";
        branch = "main";
        healthUrl = "https://djinn.dziban.net/healthz";
        tokenSecret = "djinn/alakir_api_token";
      };
    };
}
