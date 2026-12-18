# SPDX-License-Identifier: Apache-2.0

{ inputs, ... }:
{
  perSystem =
    { pkgs, rustToolchain, ... }:
    let
      inherit (pkgs) lib;
      inherit (inputs.openshell) rev;
      repo = "git+https://github.com/ai-openshell/openshell";
      lockfiles = lib.fileset.toList (lib.fileset.fileFilter (file: file.name == "Cargo.lock") ../..);

      hasWrongPin =
        pkg:
        let
          source = pkg.source or "";
          url = builtins.head (builtins.split "[?#]" source);
        in
        (url == repo || url == "${repo}.git") && source != "${url}#${rev}";

      staleLockfiles = builtins.filter (
        path: builtins.any hasWrongPin (builtins.fromTOML (builtins.readFile path)).package
      ) lockfiles;

      # The Cachix pushFilter in a setup-nix action: the store paths it never pushes. This
      # repository's must match the pinned OpenShell's, so a new tmachine intermediate OpenShell
      # keeps out of the shared cache stays out of it from here too.
      pushFilter =
        action:
        let
          matches = lib.concatMap (
            line:
            let
              m = builtins.match " *pushFilter: \"(.*)\"" line;
            in
            if m == null then [ ] else m
          ) (lib.splitString "\n" (builtins.readFile action));
        in
        assert lib.assertMsg (builtins.length matches == 1) "Expected one pushFilter in ${action}";
        builtins.head matches;
      ownPushFilter = pushFilter ../../.github/actions/setup-nix/action.yml;
      openshellPushFilter = pushFilter "${inputs.openshell}/.github/actions/setup-nix/action.yml";
    in
    {
      packages.bump-openshell = pkgs.writeShellApplication {
        name = "bump-openshell";
        runtimeInputs = [
          rustToolchain
          pkgs.git
        ];
        runtimeEnv = {
          OPENSHELL_REV = rev;
          LOCKFILES = map (lib.path.removePrefix ../..) lockfiles;
        };
        text = builtins.readFile ./bump-core.sh;
      };

      checks.openshell-pins =
        pkgs.runCommand "openshell-pins"
          {
            stale = lib.concatMapStringsSep "\n" (lib.path.removePrefix ../..) staleLockfiles;
          }
          ''
            if [[ -n "$stale" ]]; then
              echo "Expected OpenShell ${rev} in the following lockfiles" >&2
              echo "$stale" >&2
              exit 1
            fi
            touch "$out"
          '';

      checks.cachix-push-filter =
        pkgs.runCommand "cachix-push-filter"
          {
            own = ownPushFilter;
            openshell = openshellPushFilter;
          }
          ''
            if [[ "$own" != "$openshell" ]]; then
              echo "The pushFilter in .github/actions/setup-nix/action.yml differs from OpenShell ${rev}'s:" >&2
              echo "  here:      $own" >&2
              echo "  OpenShell: $openshell" >&2
              exit 1
            fi
            touch "$out"
          '';
    };
}
