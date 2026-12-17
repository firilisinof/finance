{
  lib,
  rustPlatform,
  pkg-config,
  sqlite,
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
    ];
  };
  nativeBuildInputs = [ pkg-config ];
  buildInputs = [ sqlite ];
  cargoLock.lockFile = ./Cargo.lock;
  meta = {
    description = "Personal bank imports and cash flow forecasts";
    mainProgram = "finance";
    platforms = lib.platforms.unix;
  };
}
