{
  curl,
  lib,
  libgit2,
  libssh2,
  openssl,
  pkg-config,
  rustPlatform,
  sqlite,
  src,
  zlib,
}:
let
  date = src.lastModifiedDate;
in
rustPlatform.buildRustPackage {
  __structuredAttrs = true;

  pname = "cargo";
  version = (lib.importTOML ../Cargo.toml).package.version;

  inherit src;

  cargoLock.lockFile = ../Cargo.lock;

  # The source has no Git metadata. Cargo reads its commit from this file, so
  # that `cargo -V` identifies the revision.
  postPatch = lib.optionalString (src ? rev) ''
    printf '%s\n' ${src.rev} ${builtins.substring 0 9 src.rev} \
      ${builtins.substring 0 4 date}-${builtins.substring 4 2 date}-${builtins.substring 6 2 date} \
      >git-commit-info
  '';

  cargoBuildFlags = [
    "--bin"
    "cargo"
  ];

  nativeBuildInputs = [ pkg-config ];

  # The Rust build hook selects system libraries over the bundled copies.
  buildInputs = [
    curl
    libgit2
    libssh2
    openssl
    sqlite
    zlib
  ];

  env.CFG_RELEASE_CHANNEL = "nightly";

  # The test suite needs network access and rustup.
  doCheck = false;

  meta = {
    description = "Cargo with a build cache shared between worktrees";
    homepage = "https://github.com/pveierland/cargo";
    license = with lib.licenses; [
      asl20
      mit
    ];
    mainProgram = "cargo";
    platforms = lib.platforms.linux;
  };
}
