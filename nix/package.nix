# hecate-greetd: the Rust supervisor, wrapped with the compositor it runs in and the native
# shell whose `greeter` command is the login screen.
{
  lib,
  rustPlatform,
  makeWrapper,
  # The native shell (hecate's packages.hecate-shell-native): `hecate-shell greeter`.
  hecate-shell,
  hecate,
}:
rustPlatform.buildRustPackage {
  pname = "hecate-greetd";
  version = "0.1.0";
  src = lib.fileset.toSource {
    root = ../.;
    fileset = lib.fileset.unions [
      ../Cargo.toml
      ../Cargo.lock
      ../src
    ];
  };
  cargoLock.lockFile = ../Cargo.lock;

  nativeBuildInputs = [ makeWrapper ];

  postInstall = ''
    wrapProgram $out/bin/hecate-greetd \
      --set-default HECATE_GREETD_SHELL ${lib.getExe hecate-shell} \
      --set-default HECATE_GREETD_HECATE ${lib.getExe hecate}
  '';

  meta = {
    description = "greetd greeter for hecate: the haiiro login screen over hecate's blob background";
    homepage = "https://github.com/Kex1016/hecate-greetd";
    license = lib.licenses.gpl3Plus;
    mainProgram = "hecate-greetd";
    platforms = lib.platforms.linux;
  };
}
