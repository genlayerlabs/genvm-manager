{
  description = "tests/runner unit-test Python environment (pinned, independent flake)";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-25.05";
    flake-utils.url = "github:numtide/flake-utils";
  };

  outputs =
    {
      self,
      nixpkgs,
      flake-utils,
    }:
    flake-utils.lib.eachDefaultSystem (
      system:
      let
        pkgs = import nixpkgs { inherit system; };
      in
      {
        # The runner packages are imported from the working tree via PYTHONPATH,
        # so the env carries only their third-party dependencies
        packages.default = pkgs.python312.withPackages (ps: [
          ps.pytest
          ps.aiohttp
        ]);
      }
    );
}
