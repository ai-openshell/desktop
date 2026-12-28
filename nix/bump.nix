# SPDX-License-Identifier: Apache-2.0

{ inputs, ... }:
let
  lock = builtins.fromJSON (builtins.readFile ../flake.lock);
  root = lock.nodes.${lock.root};
in
{
  flake.openshellRev = inputs.openshell.rev;
  flake.openshellTag = lock.nodes.${root.inputs.openshell}.original.ref or "";

  perSystem =
    { pkgs, rustToolchain, ... }:
    let
      inherit (pkgs) lib;
      inherit (inputs.openshell) rev;
      repo = "git+https://github.com/ai-openshell/openshell";
      lockfiles = lib.fileset.toList (lib.fileset.fileFilter (file: file.name == "Cargo.lock") ../.);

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
    in
    {
      packages.update = pkgs.writeShellApplication {
        name = "update";
        runtimeInputs = [
          rustToolchain
          pkgs.git
          pkgs.oras
        ];
        runtimeEnv = {
          OPENSHELL_REV = rev;
          LOCKFILES = map (lib.path.removePrefix ../.) lockfiles;
        };
        text = builtins.readFile ./update.sh;
      };

      checks.openshell-pins =
        pkgs.runCommand "openshell-pins"
          {
            stale = lib.concatMapStringsSep "\n" (lib.path.removePrefix ../.) staleLockfiles;
          }
          ''
            if [[ -n "$stale" ]]; then
              echo "Expected OpenShell ${rev} in the following lockfiles" >&2
              echo "$stale" >&2
              exit 1
            fi
            touch "$out"
          '';
    };
}
