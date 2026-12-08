{ pkgs, package }:
let
  customGit = pkgs.writeShellScriptBin "git" ''
    exec ${pkgs.git}/bin/git "$@"
  '';
  overridden = package.override { git = customGit; };
  viaWithGit = package.withGit customGit;
  checks = [
    {
      ok = package.git.outPath == pkgs.git.outPath;
      why = "default package.git must match pkgs.git";
    }
    {
      ok = overridden.git.outPath == customGit.outPath;
      why = "overridden.git must match customGit";
    }
    {
      ok = overridden.rev == package.rev;
      why = "overridden.rev must preserve package.rev";
    }
    {
      ok =
        package.binaries == [
          "cn"
          "conaryd"
          "conary-mcp"
        ];
      why = "package.binaries must list cn, conaryd, conary-mcp";
    }
    {
      ok = overridden.binaries == package.binaries;
      why = "overridden.binaries must match package.binaries";
    }
    {
      ok = overridden.unwrapped.outPath == package.unwrapped.outPath;
      why = "overriding git must reuse unwrapped binaries";
    }
    {
      ok = viaWithGit.outPath == overridden.outPath;
      why = "withGit and override must produce the same derivation";
    }
  ];
  failed = builtins.filter (c: !c.ok) checks;
in
if failed != [ ] then
  throw (builtins.concatStringsSep "; " (map (c: c.why) failed))
else
  pkgs.runCommand "conary-package-git"
    {
      nativeBuildInputs = [ pkgs.git ];
      passthru.testFiles = [ "checks/package-git.nix" ];
    }
    ''
      export HOME="$TMPDIR/home"
      mkdir -p "$HOME"
      git init repo
      cd repo
      git config user.name Fixture
      git config user.email fixture@example.invalid
      echo carried > file
      git add file
      git commit -m fixture
      git remote add origin https://github.com/fixture/repo.git
      # Keep the GitHub-shaped origin local, including the notes lookup.
      git config url."$PWD".insteadOf https://github.com/fixture/repo.git
      PATH= ${package}/bin/cn --ledger "$TMPDIR/no-ledger" why file:1 -C "$PWD" > result
      grep -q '"source":"notes"' result
      # All entry points, including the daemon, carry the same pinned git.
      for program in cn conaryd conary-mcp; do
        grep -q '${pkgs.git}/bin' ${package}/bin/$program
      done

      PATH= ${overridden}/bin/cn --ledger "$TMPDIR/no-ledger" why file:1 -C "$PWD" > overridden-result
      grep -q '"source":"notes"' overridden-result
      for program in cn conaryd conary-mcp; do
        grep -q '${customGit}/bin' ${overridden}/bin/$program
        if grep -q '${pkgs.git}/bin' ${overridden}/bin/$program; then
          echo "$program still references default pkgs.git" >&2
          exit 1
        fi
      done
      touch $out
    ''
