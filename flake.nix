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
            # A service may have no Bash on PATH. Fail before opening a database.
            rc=0
            env -i PATH=/nonexistent ${finance}/bin/finance-agent --notify --review-month 2000-01-01 2>error || rc=$?
            cat error
            test "$rc" = 2
            grep -Fq -- '--notify cannot be combined with --review-month' error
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
            jq
          ];
        };
      });
      formatter = eachSystem (pkgs: pkgs.nixfmt);
    };
}
