# The marketplace server, `intelicraft-marketplace`.
{
  lib,
  rustPlatform,
  pkg-config,
  sqlite,
  aws-lc,
}:

let
  manifest = (lib.importTOML ../Cargo.toml).package;
in
rustPlatform.buildRustPackage {
  pname = manifest.name;
  inherit (manifest) version;

  src = lib.fileset.toSource {
    root = ../.;
    fileset = lib.fileset.unions [
      ../Cargo.toml
      ../Cargo.lock
      ../src
      # Embedded in the binary by `sqlx::migrate!`.
      ../migrations
    ];
  };

  cargoLock = {
    lockFile = ../Cargo.lock;
    # The git dependency on InteliCraft/editor. After moving its tag in
    # Cargo.toml, put the new hash here: build once with `lib.fakeHash`
    # and copy the hash Nix reports.
    outputHashes = {
      "plugin-manifest-0.1.0" = "sha256-ya99ifgh3lnPNjcx7QAUvqz6nT8ZodEZMOJB7XXzLrY=";
    };
  };

  # Newer nixpkgs (nixos-26.11) links libsqlite3-sys against the system
  # SQLite instead of its bundled copy; without these the link fails with
  # "cannot find -lsqlite3".
  nativeBuildInputs = [ pkg-config ];
  buildInputs = [
    sqlite
    # nixpkgs sets AWS_LC_SYS_USE_SYSTEM=1, so aws-lc-sys (rustls and
    # jsonwebtoken) links this instead of building its own copy.
    aws-lc
  ];

  # The tests start servers on loopback and build TLS clients, which want
  # the system's CA certificates; the build sandbox has none. CI runs them
  # with `cargo test`.
  doCheck = false;

  meta = {
    description = "The Intelicraft plugin marketplace server";
    homepage = "https://github.com/InteliCraft/marketplace";
    license = with lib.licenses; [
      mit
      asl20
    ];
    mainProgram = "intelicraft-marketplace";
    platforms = lib.platforms.linux;
  };
}
