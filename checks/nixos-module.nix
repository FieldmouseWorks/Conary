{
  self,
  nixpkgs,
  pkgs,
}:
let
  eval =
    extra:
    nixpkgs.lib.nixosSystem {
      inherit pkgs;
      modules = [
        self.nixosModules.default
        {
          system.stateVersion = "26.05";
          boot.loader.grub.enable = false;
          fileSystems."/" = {
            device = "nodev";
            fsType = "ext4";
          };
          users.users.conary = {
            isSystemUser = true;
            group = "conary";
          };
          users.groups.conary = { };
          services.conary = {
            enable = true;
            user = "conary";
            anchorRepo = "acme/ledger";
            owners = [ "acme" ];
          };
        }
        extra
      ];
    };

  ok = (eval { }).config;
  stewardMissingReviewer =
    (eval {
      services.conary.ownContexts = [ "conary/steward" ];
    }).config;
  nonBotReviewer =
    (eval {
      services.conary.reviewers = [
        {
          login = "alice";
          id = 1;
        }
      ];
    }).config;
  handWrittenPolicy =
    (eval {
      environment.variables.CONARY_POLICY = "/tmp/handwritten.json";
    }).config;
  withTrust =
    (eval {
      services.conary = {
        signerWorkflows = [
          "FieldmouseWorks/Conary/.github/workflows/attest.yml"
          "acme/ci/.github/workflows/gate.yaml"
        ];
        freshRunners = "conary-fresh-";
        producers = [
          {
            name = "judge";
            key = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
            checks = [ "conary/judgment" ];
          }
        ];
      };
    }).config;
  bothProducers =
    (eval {
      services.conary = {
        producers = [
          {
            name = "judge";
            key = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
            checks = [ "conary/judgment" ];
          }
        ];
        producersFile = "/etc/conary/producers.json";
      };
    }).config;
  badSigner =
    (eval {
      services.conary.signerWorkflows = [ "not-a-workflow" ];
    }).config;
  blankFresh =
    (eval {
      services.conary.freshRunners = "   ";
    }).config;

  failedAssertions = cfg: map (a: a.message) (builtins.filter (a: !a.assertion) cfg.assertions);

  checks = [
    {
      ok = failedAssertions ok == [ ];
      why = "default stewardless config must pass assertions: ${builtins.toJSON (failedAssertions ok)}";
    }
    {
      ok = ok.services.conary.dir == "/var/lib/conary";
      why = "default ledger dir must be /var/lib/conary";
    }
    {
      ok =
        ok.services.conary.env.CONARY_OWN_CONTEXTS == "" && ok.services.conary.env.CONARY_REVIEWERS == "";
      why = "default config must be stewardless (empty ownContexts and reviewers)";
    }
    {
      ok =
        ok.systemd.services ? conary-access
        && ok.systemd.services ? conary-sync
        && ok.systemd.services ? "conary-sync@"
        && ok.systemd.services ? conaryd;
      why = "all conary-* services must be defined";
    }
    {
      ok = ok.systemd.services.conary-sync.serviceConfig.SuccessExitStatus == [ 75 ];
      why = "conary-sync must treat exit 75 (GitHub unavailable) as success";
    }
    {
      ok = ok.systemd.services.conaryd.environment.CONARY_INDEX_DIR == "/var/cache/private/conaryd";
      why = "conaryd must point CONARY_INDEX_DIR at /var/cache/private/conaryd";
    }
    {
      ok = ok.systemd.paths ? conaryd && ok.systemd.timers ? conary-sync;
      why = "conaryd.path and conary-sync.timer must be defined";
    }
    {
      ok = failedAssertions stewardMissingReviewer != [ ];
      why = "steward context without reviewers must fail assertions";
    }
    {
      ok = failedAssertions nonBotReviewer != [ ];
      why = "non-bot reviewer must fail assertions";
    }
    {
      ok = failedAssertions handWrittenPolicy != [ ];
      why = "hand-written CONARY_POLICY must fail assertions";
    }
    {
      ok =
        !(ok.services.conary.env ? CONARY_SIGNER_WORKFLOWS)
        && !(ok.services.conary.env ? CONARY_FRESH_RUNNERS)
        && !(ok.services.conary.env ? CONARY_PRODUCER_KEYS);
      why = "default config must omit empty trust env vars";
    }
    {
      ok = failedAssertions withTrust == [ ];
      why = "populated trust config must pass assertions: ${builtins.toJSON (failedAssertions withTrust)}";
    }
    {
      ok =
        withTrust.services.conary.env.CONARY_SIGNER_WORKFLOWS
        == "FieldmouseWorks/Conary/.github/workflows/attest.yml,acme/ci/.github/workflows/gate.yaml"
        && withTrust.services.conary.env.CONARY_FRESH_RUNNERS == "conary-fresh-"
        && withTrust.services.conary.env ? CONARY_PRODUCER_KEYS;
      why = "populated trust config must export CONARY_SIGNER_WORKFLOWS, CONARY_FRESH_RUNNERS, and CONARY_PRODUCER_KEYS";
    }
    {
      ok = failedAssertions bothProducers != [ ];
      why = "producers and producersFile together must fail assertions";
    }
    {
      ok = failedAssertions badSigner != [ ];
      why = "malformed signerWorkflows must fail assertions";
    }
    {
      ok = failedAssertions blankFresh != [ ];
      why = "blank freshRunners must fail assertions";
    }
  ];

  failed = builtins.filter (c: !c.ok) checks;
in
if failed != [ ] then
  throw (builtins.concatStringsSep "; " (map (c: c.why) failed))
else
  pkgs.runCommand "conary-nixos-module"
    {
      passthru.testFiles = [
        "nix/module.nix"
        "checks/nixos-module.nix"
      ];
    }
    ''
      test -f ${ok.services.conary.env.CONARY_POLICY}
      test -x ${ok.services.conary.writer}/bin/conary-writer
      touch $out
    ''
