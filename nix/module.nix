# Conary NixOS module (`services.conary.*`):
# - `conary-access.service`: normalizes ledger directory ownership, modes, and ACLs
# - `conary-sync.service` / `conary-sync.timer` / `conary-sync@.service`: syncs
#   repositories into the signed ledger and publishes `refs/notes/conary`
# - `conaryd.service` / `conaryd.path`: read-only Unix-socket JSON-RPC daemon
#   (DynamicUser, PrivateNetwork, ProtectHome)
conaryFlake:
{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.services.conary;
  inherit (lib) mkOption types;

  githubAuthor = types.submodule {
    options = {
      login = mkOption {
        type = types.str;
        description = "GitHub login, used only in messages.";
      };
      id = mkOption {
        type = types.ints.positive;
        description = "Numeric GitHub account ID (REST user.id or GraphQL databaseId), never an App ID.";
      };
    };
  };

  accountList = lib.concatMapStringsSep "," (a: "${a.login}:${toString a.id}");
  notBots = map (a: a.login) (
    lib.filter (a: !(lib.hasSuffix "[bot]" a.login)) (cfg.reviewers ++ cfg.reviewAuthors)
  );
  blankOwnContexts = lib.filter (c: builtins.match "[[:space:]]*" c != null) cfg.ownContexts;
  stewardContexts = lib.filter (
    c: c != "conary/train" && builtins.match "[[:space:]]*" c == null
  ) cfg.ownContexts;
  badSignerWorkflows = lib.filter (
    s: builtins.match "[^/@]+/[^/@]+/\\.github/workflows/[^/@]+" s == null
  ) cfg.signerWorkflows;
  producerSubmodule = types.submodule {
    options = {
      name = mkOption {
        type = types.str;
        description = "Producer identity matching `producer` in signed service statements.";
      };
      key = mkOption {
        type = types.str;
        description = "32-byte Ed25519 public key encoded as unpadded base64url.";
      };
      checks = mkOption {
        type = types.listOf types.str;
        description = "Non-empty list of exact check names or prefixes ending in `*`.";
      };
    };
  };

  socket = "/run/conary/conaryd.sock";
  syncCache = "${cfg.cacheDir}/sync";
  hasSyncTargets = cfg.owners != [ ] || cfg.repos != [ ];

  handWritten =
    let
      rendered = {
        CONARY_POLICY = p: p == cfg.env.CONARY_POLICY;
      };
      units =
        kind: lib.mapAttrs' (n: s: lib.nameValuePair "systemd.${kind}.${n}.environment" s.environment);
      scopes = {
        "environment.variables" = config.environment.variables;
        "environment.sessionVariables" = config.environment.sessionVariables;
      }
      // units "services" config.systemd.services
      // units "user.services" config.systemd.user.services;
      set =
        env: lib.filter (v: env ? ${v} && !rendered.${v} (toString env.${v})) (lib.attrNames rendered);
    in
    lib.concatLists (lib.mapAttrsToList (where: env: map (v: "${where}.${v}") (set env)) scopes);

  writerCn = pkgs.writeShellApplication {
    name = "conary-writer";
    runtimeInputs = [ cfg.package ];
    text =
      lib.optionalString (cfg.auth.envFile != null) ''
        # shellcheck source=/dev/null
        . ${lib.escapeShellArg cfg.auth.envFile}
      ''
      + lib.optionalString (cfg.auth.tokenCommand != null) ''
        export CONARY_TOKEN_COMMAND=${lib.escapeShellArg cfg.auth.tokenCommand}
      ''
      + ''
        ${lib.concatStringsSep "\n" (
          lib.mapAttrsToList (k: v: "export ${k}=${lib.escapeShellArg v}") cfg.env
        )}
        export CONARY_CACHE_DIR=${lib.escapeShellArg syncCache}
        export CONARY_INDEX_DIR=${lib.escapeShellArg syncCache}
        exec ${cfg.package}/bin/cn "$@"
      '';
  };
in
{
  options.services.conary = {
    enable = lib.mkEnableOption "Conary provenance ledger, sync timer, and read-only daemon";

    package = mkOption {
      type = types.package;
      default = conaryFlake.packages.${pkgs.stdenv.hostPlatform.system}.default.override {
        git = config.programs.git.package;
      };
      defaultText = lib.literalExpression "conary.packages.\${system}.default.override { git = config.programs.git.package; }";
      description = "Conary package providing `cn`, `conaryd`, and `conary-mcp`, wrapped with git.";
    };

    user = mkOption {
      type = types.str;
      example = "conary";
      description = "Local Unix user owning the ledger directory and running sync passes.";
    };

    dir = mkOption {
      type = types.str;
      default = "/var/lib/conary";
      description = ''
        Ledger directory holding `ops.jsonl`, `key`, `key.pub`, `anchor`,
        `segments/`, and `checkpoints/`. Persist this path if `/` is ephemeral.
      '';
    };

    cacheDir = mkOption {
      type = types.str;
      default = "/var/cache/conary";
      description = ''
        Root directory for rebuildable, unsnapshotted per-consumer Conary
        cache (`cache.db`) and index (`ledger-index.db`) directories.
      '';
    };

    anchorRepo = mkOption {
      type = types.strMatching "[^/]+/[^/]+";
      example = "owner/ledger";
      description = ''
        GitHub repository (`OWNER/NAME`) keeping the ledger anchor at
        `refs/conary/anchor`.
      '';
    };

    owners = mkOption {
      type = types.listOf types.str;
      default = [ ];
      description = ''
        GitHub users and organizations whose non-archived, non-fork
        repositories are discovered and synced on `syncInterval`.
      '';
    };

    repos = mkOption {
      type = types.listOf (types.strMatching "[^/]+/[^/]+");
      default = [ ];
      description = "Explicit `OWNER/NAME` repositories synced on `syncInterval` in addition to `owners`.";
    };

    syncInterval = mkOption {
      type = types.str;
      default = "15min";
      description = "Delay after a `conary-sync` pass finishes before the next pass starts.";
    };

    daemon = mkOption {
      type = types.bool;
      default = true;
      description = "Run `conaryd` to serve read-only ledger JSON-RPC calls on `${socket}`.";
    };

    auth = {
      envFile = mkOption {
        type = types.nullOr types.str;
        default = null;
        example = "/run/secrets/conary-github.env";
        description = ''
          Optional shell-sourceable environment file loaded by `conary-writer`
          and `conary-sync` before running `cn` (for example setting `GH_TOKEN`
          or a token helper socket variable).
        '';
      };

      tokenCommand = mkOption {
        type = types.nullOr types.str;
        default = null;
        example = "/usr/local/bin/gh-token get";
        description = ''
          Optional `CONARY_TOKEN_COMMAND` printing a GitHub token for the
          owner or `OWNER/NAME` passed as its last argument.
        '';
      };
    };

    policy = mkOption {
      type = types.submodule {
        options =
          let
            paths =
              what:
              mkOption {
                type = types.listOf types.str;
                default = [ ];
                description = "Path regexes ${what}.";
              };
            rules = {
              r2 = paths "that make a change R2";
              docs = paths "naming documentation-only paths";
              notDocs = paths "that are never documentation, whatever `docs` says";
              live = mkOption {
                type = types.nullOr types.bool;
                default = null;
                description = "Whether landing goes live (R1) rather than changing nothing outside the repo (R0).";
              };
            };
          in
          rules
          // {
            r2 = rules.r2 // {
              default = [
                "(^|/)CODEOWNERS$"
                "(^|/)secrets?/"
                "(^|/)\\.sops\\.yaml$"
                "\\.sops\\.(ya?ml|json|env)$"
              ];
            };
            repos = mkOption {
              type = types.attrsOf (types.submodule { options = rules; });
              default = { };
              example = lib.literalExpression ''
                { "owner/app" = { r2 = [ "^migrations/" ]; docs = [ "^docs/" ]; live = true; }; }
              '';
              description = "Per-repository (`OWNER/NAME`) additions to the class policy.";
            };
          };
      };
      default = { };
      description = "Conary class policy validated at build time by `cn policy` and exported via `CONARY_POLICY`.";
    };

    sessionLinks = mkOption {
      type = types.listOf (types.strMatching "[^/]+/[^/]+");
      default = [ ];
      example = [ "owner/repo" ];
      description = "Repositories (`OWNER/NAME`) whose git notes may include agent session/thread links.";
    };

    reviewers = mkOption {
      type = types.listOf githubAuthor;
      default = [ ];
      description = ''
        GitHub App bot accounts (`SLUG[bot]`) whose commit statuses settle
        landings when `ownContexts` names a steward status context. Leave empty
        for direct GitHub PR merges.
      '';
    };

    reviewAuthors = mkOption {
      type = types.listOf githubAuthor;
      default = [ ];
      description = "GitHub App bot accounts (`SLUG[bot]`) whose PR posts are recorded as unattested reviews.";
    };

    reviewAdapter = mkOption {
      type = types.enum [
        "conary"
        "codex"
      ];
      default = "conary";
      description = "Review protocol spoken by `reviewAuthors` (`CONARY_REVIEW_ADAPTER`).";
    };

    ownContexts = mkOption {
      type = types.listOf types.str;
      default = [ ];
      description = ''
        Steward commit status contexts excluded from CI evidence. When empty
        (default), directly merged GitHub PRs record a `land` with `merge`
        authority.
      '';
    };

    signerWorkflows = mkOption {
      type = types.listOf types.str;
      default = [ ];
      example = [ "FieldmouseWorks/Conary/.github/workflows/attest.yml" ];
      description = ''
        Trusted CI signer workflows (`owner/repo/.github/workflows/FILE`)
        exported via `CONARY_SIGNER_WORKFLOWS` when non-empty.
      '';
    };

    freshRunners = mkOption {
      type = types.nullOr types.str;
      default = null;
      example = "conary-ephemeral-";
      description = ''
        Prefix for single-use self-hosted runner names exported via
        `CONARY_FRESH_RUNNERS`. When null, only GitHub-hosted runners count for
        CI attestations.
      '';
    };

    producers = mkOption {
      type = types.listOf producerSubmodule;
      default = [ ];
      description = ''
        Inline trusted Ed25519 service producer entries rendered to a JSON file
        and exported via `CONARY_PRODUCER_KEYS`. Mutually exclusive with
        `producersFile`.
      '';
    };

    producersFile = mkOption {
      type = types.nullOr types.str;
      default = null;
      example = "/etc/conary/producers.json";
      description = ''
        Path to an existing JSON file of trusted Ed25519 service producer keys,
        exported via `CONARY_PRODUCER_KEYS`. Mutually exclusive with
        `producers`.
      '';
    };

    env = mkOption {
      type = types.attrsOf types.str;
      readOnly = true;
      default = {
        CONARY_LEDGER = cfg.dir;
        CONARY_ANCHOR_REPO = cfg.anchorRepo;
        CONARY_REVIEWERS = accountList cfg.reviewers;
        CONARY_REVIEW_AUTHORS = accountList cfg.reviewAuthors;
        CONARY_REVIEW_ADAPTER = cfg.reviewAdapter;
        CONARY_OWN_CONTEXTS = lib.concatStringsSep "," cfg.ownContexts;
        CONARY_SESSION_LINKS = lib.concatStringsSep "," cfg.sessionLinks;
        CONARY_POLICY = "${pkgs.runCommand "conary-policy.json"
          {
            policy = builtins.toJSON {
              inherit (cfg.policy)
                r2
                docs
                live
                notDocs
                ;
              repos = lib.mapAttrs (_: r: lib.filterAttrs (_: v: v != null) r) cfg.policy.repos;
            };
            passAsFile = [ "policy" ];
          }
          ''
            ${cfg.package}/bin/cn policy "$policyPath" >/dev/null
            cp "$policyPath" "$out"
          ''
        }";
      }
      // lib.optionalAttrs (cfg.signerWorkflows != [ ]) {
        CONARY_SIGNER_WORKFLOWS = lib.concatStringsSep "," cfg.signerWorkflows;
      }
      // lib.optionalAttrs (cfg.freshRunners != null) {
        CONARY_FRESH_RUNNERS = cfg.freshRunners;
      }
      // lib.optionalAttrs (cfg.producersFile != null) {
        CONARY_PRODUCER_KEYS = cfg.producersFile;
      }
      // lib.optionalAttrs (cfg.producers != [ ]) {
        CONARY_PRODUCER_KEYS = "${pkgs.writeText "conary-producers.json" (builtins.toJSON cfg.producers)}";
      };
      defaultText = lib.literalExpression "{ CONARY_LEDGER = dir; CONARY_ANCHOR_REPO = anchorRepo; ... }";
      description = "Environment variables passed to ledger writers (`cn`).";
    };

    writer = mkOption {
      type = types.package;
      readOnly = true;
      default = writerCn;
      defaultText = lib.literalMD "`conary-writer`, a wrapper running `cn` with the configured ledger environment and auth";
      description = "Wrapper executable (`conary-writer`) running `cn` with the ledger's writer environment and auth.";
    };
  };

  config = lib.mkIf cfg.enable {
    assertions = [
      {
        assertion = config.users.users ? ${cfg.user};
        message = "services.conary.user (${cfg.user}) must name a user declared in users.users.";
      }
      {
        assertion =
          (cfg.package.git or null) == null || cfg.package.git.outPath == config.programs.git.package.outPath;
        message = "services.conary.package wraps git ${
          toString (cfg.package.git or "")
        }, not programs.git.package (${toString config.programs.git.package}): leave services.conary.package at its default or override { git = config.programs.git.package; }.";
      }
      {
        assertion =
          let
            req = [
              "cn"
            ]
            ++ lib.optionals cfg.daemon [
              "conaryd"
              "conary-mcp"
            ];
          in
          lib.all (b: lib.elem b (cfg.package.binaries or req)) req;
        message = "services.conary.package does not declare all required Conary binaries in passthru.binaries.";
      }
      {
        assertion = handWritten == [ ];
        message = "services.conary: ${lib.concatStringsSep ", " handWritten} set by hand. Configure services.conary.policy instead.";
      }
      {
        assertion = blankOwnContexts == [ ];
        message = "services.conary.ownContexts: entries must be non-empty status context names.";
      }
      {
        assertion = stewardContexts == [ ] || cfg.reviewers != [ ];
        message = "services.conary.reviewers: name at least one App bot account (SLUG[bot]) when services.conary.ownContexts sets a steward status context (${lib.concatStringsSep ", " stewardContexts}).";
      }
      {
        assertion = notBots == [ ];
        message = "services.conary: ${lib.concatStringsSep ", " notBots} in reviewers or reviewAuthors is not a GitHub App bot (SLUG[bot]).";
      }
      {
        assertion = badSignerWorkflows == [ ];
        message = "services.conary.signerWorkflows: invalid entries (${lib.concatStringsSep ", " badSignerWorkflows}); expected owner/repo/.github/workflows/FILE.";
      }
      {
        assertion = cfg.freshRunners == null || builtins.match "[[:space:]]*" cfg.freshRunners == null;
        message = "services.conary.freshRunners must be null or a non-blank runner name prefix.";
      }
      {
        assertion = !(cfg.producers != [ ] && cfg.producersFile != null);
        message = "services.conary.producers and services.conary.producersFile are mutually exclusive.";
      }
    ];

    environment.systemPackages = [ cfg.package ];
    environment.variables = {
      CONARY_LEDGER = cfg.dir;
      CONARY_ANCHOR_REPO = cfg.anchorRepo;
    }
    // lib.optionalAttrs cfg.daemon { CONARY_SOCKET = socket; };

    systemd.tmpfiles.settings.conary = {
      ${cfg.cacheDir}.d = {
        mode = "0755";
        user = "root";
        group = "root";
      };
      ${syncCache}.d = {
        mode = "0700";
        user = cfg.user;
        group = config.users.users.${cfg.user}.group;
      };
      ${cfg.dir}.d = {
        mode = "0755";
        user = cfg.user;
        group = config.users.users.${cfg.user}.group;
      };
      "/run/conary-access".d = {
        mode = "0700";
        user = "root";
        group = "root";
      };
    };

    systemd.paths.conaryd = lib.mkIf cfg.daemon {
      wantedBy = [ "paths.target" ];
      pathConfig.PathExists = "${cfg.dir}/key.pub";
    };

    systemd.timers.conary-sync = lib.mkIf hasSyncTargets {
      wantedBy = [ "timers.target" ];
      timerConfig = {
        OnBootSec = "2min";
        OnUnitInactiveSec = cfg.syncInterval;
        Persistent = true;
      };
    };

    systemd.services = {
      conary-access = {
        description = "Conary: normalize ledger directory ownership and ACLs";
        wantedBy = [ "multi-user.target" ];
        after = [ "systemd-tmpfiles-setup.service" ];
        serviceConfig = {
          Type = "oneshot";
          RemainAfterExit = true;
          ExecStart = lib.escapeShellArgs [
            "${cfg.package}/bin/cn"
            "--ledger"
            cfg.dir
            "ledger"
            "access"
            cfg.user
          ];
        };
      };

      conary-sync = lib.mkIf hasSyncTargets {
        description = "Conary: sync repositories into the provenance ledger";
        after = [
          "network-online.target"
          "conary-access.service"
        ];
        wants = [ "network-online.target" ];
        restartIfChanged = false;
        serviceConfig = {
          Type = "oneshot";
          User = cfg.user;
          ExecStart = lib.escapeShellArgs (
            [
              "${writerCn}/bin/conary-writer"
              "sync"
              "--init-if-missing"
            ]
            ++ lib.concatMap (o: [
              "--owner"
              o
            ]) cfg.owners
            ++ cfg.repos
          );
          # Exit 75 means GitHub was transiently unavailable; retry on syncInterval.
          SuccessExitStatus = [ 75 ];
          TimeoutStartSec = "30min";
          Nice = 10;
        };
      };

      "conary-sync@" = {
        description = "Conary: sync %I into the provenance ledger";
        after = [
          "network-online.target"
          "conary-access.service"
        ];
        wants = [ "network-online.target" ];
        restartIfChanged = false;
        serviceConfig = {
          Type = "oneshot";
          User = cfg.user;
          ExecStart = "${writerCn}/bin/conary-writer sync --init-if-missing %I";
          SuccessExitStatus = [ 75 ];
          TimeoutStartSec = "30min";
          Nice = 10;
        };
      };

      conaryd = lib.mkIf cfg.daemon {
        description = "Conary: serve the provenance ledger on ${socket}";
        wantedBy = [ "multi-user.target" ];
        after = [ "conary-access.service" ];
        wants = [ "conary-access.service" ];
        stopIfChanged = false;
        unitConfig.ConditionPathExists = "${cfg.dir}/key.pub";
        environment = {
          CONARY_LEDGER = cfg.dir;
          CONARY_SOCKET = socket;
          # With DynamicUser = true, CacheDirectory = "conaryd" creates
          # /var/cache/private/conaryd as the real 0700 directory and symlinks
          # /var/cache/conaryd to it; conaryd rejects a symlinked CONARY_INDEX_DIR.
          CONARY_INDEX_DIR = "/var/cache/private/conaryd";
        };
        serviceConfig = {
          ExecStart = "${cfg.package}/bin/conaryd";
          DynamicUser = true;
          RuntimeDirectory = "conary";
          RuntimeDirectoryMode = "0755";
          CacheDirectory = "conaryd";
          CacheDirectoryMode = "0700";
          UMask = "0000";
          ProtectHome = true;
          PrivateNetwork = true;
          RestrictAddressFamilies = [ "AF_UNIX" ];
          CapabilityBoundingSet = "";
          Restart = "always";
          RestartSec = 1;
        };
      };
    };
  };
}
