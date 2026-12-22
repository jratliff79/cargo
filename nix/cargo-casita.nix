{
  cargo,
  casita-cargo-storage,
  coreutils,
  lib,
  runtimeShell,
  shellcheck-minimal,
  stdenvNoCC,
}:
stdenvNoCC.mkDerivation {
  __structuredAttrs = true;

  pname = "cargo-casita";
  inherit (cargo) version;

  src = ./cargo-casita.sh;
  dontUnpack = true;

  installPhase = ''
    runHook preInstall

    install -D "$src" "$out/bin/cargo"
    substituteInPlace "$out/bin/cargo" \
      --replace-fail @cargo@ ${lib.getExe cargo} \
      --replace-fail @install@ ${lib.getExe' coreutils "install"} \
      --replace-fail @provider@ ${lib.getExe casita-cargo-storage} \
      --replace-fail @shell@ ${runtimeShell}

    runHook postInstall
  '';

  nativeInstallCheckInputs = [ shellcheck-minimal ];
  doInstallCheck = true;
  installCheckPhase = ''
    runHook preInstallCheck
    shellcheck "$out/bin/cargo"
    runHook postInstallCheck
  '';

  meta = cargo.meta // {
    description = "Cargo that shares build artifacts through a local Casita repository";
  };
}
