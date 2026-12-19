{
  description = "Finance CLI for personal bank imports and cash flow forecasts";
  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
  inputs.systems.url = "github:nix-systems/triplet";
  outputs =
    {
      self,
      nixpkgs,
      systems,
    }:
    let
      eachSystem = f: nixpkgs.lib.genAttrs (import systems) (system: f nixpkgs.legacyPackages.${system});
    in
    {
      packages = eachSystem (pkgs: rec {
        default = finance;
        finance = pkgs.callPackage ./package.nix { };
      });
      checks = eachSystem (
        pkgs:
        let
          inherit (self.packages.${pkgs.stdenv.hostPlatform.system}) finance;
        in
        {
          inherit finance;
          agent-start = pkgs.runCommand "finance-agent-start" { } ''
            # Validation must work in the service before opening a database or starting Codex.
            rc=0
            env -i PATH=/nonexistent ${finance}/bin/finance agent --notify --review-month 2000-01-01 2>error || rc=$?
            cat error
            test "$rc" = 2
            grep -Fq -- '--notify' error
            grep -Fq -- '--review-month' error
            env -i PATH=/nonexistent ${finance}/bin/finance review --help > /dev/null
            touch "$out"
          '';
        }
      );
      devShells = eachSystem (pkgs: {
        default = pkgs.mkShell {
          packages = with pkgs; [
            cargo
            rustc
            clippy
            rustfmt
            rust-analyzer
            pkg-config
            sqlite
          ];
        };
      });
      formatter = eachSystem (pkgs: pkgs.nixfmt);
    };
}
