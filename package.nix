{
  lib,
  rustPlatform,
  pkg-config,
  sqlite,
  jq,
}:
rustPlatform.buildRustPackage {
  pname = "finance";
  version = (lib.importTOML ./Cargo.toml).package.version;
  src = lib.fileset.toSource {
    root = ./.;
    fileset = lib.fileset.unions [
      ./Cargo.toml
      ./Cargo.lock
      ./src
      ./migrations
      ./tests
      ./scripts
    ];
  };
  nativeBuildInputs = [ pkg-config ];
  buildInputs = [ sqlite ];
  nativeCheckInputs = [ jq ];
  postInstall = ''
    install -Dm755 scripts/finance-agent "$out/bin/finance-agent"
    substituteInPlace "$out/bin/finance-agent" --replace-fail 'if ! jq ' 'if ! ${lib.getExe jq} '
    patchShebangs "$out/bin/finance-agent"
  '';
  cargoLock.lockFile = ./Cargo.lock;
  meta = {
    description = "Personal bank imports and cash flow forecasts";
    mainProgram = "finance";
    platforms = lib.platforms.unix;
  };
}
