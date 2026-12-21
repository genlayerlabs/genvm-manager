# Fetches the pinned external artifacts (toolchains, runner C sources, ...) used
# across the manager and the executor build. Returns an attrset keyed by dep
# name -> fixed-output derivation.
#
# This used to live in the executor (runners/support/deps/). It was hoisted to
# the genvm-manager umbrella: the manager owns the dep set and passes it down to
# the executor via args (see flake.nix `deps` and the executor's runners).
{ pkgs }:
let
  deps-data = builtins.fromJSON (builtins.readFile ./dependency-urls.json);

  fetch-dep = import ./fetch-dep.nix { inherit pkgs; };
  dep-name =
    entry:
    if entry ? alternative_name && entry.alternative_name != null then
      entry.alternative_name
    else
      entry.name;

  included = builtins.filter (entry: dep-name entry != "_") deps-data;

  result = builtins.listToAttrs (
    builtins.map (entry: {
      name = dep-name entry;
      value = fetch-dep entry;
    }) included
  );

  must-preload-drvs = builtins.map (entry: result.${dep-name entry}) (
    builtins.filter (entry: entry.must_preload or false) included
  );
in
builtins.foldl' (acc: drv: builtins.seq drv.drvPath acc) result must-preload-drvs
