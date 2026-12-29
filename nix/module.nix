# NixOS module: `services.intelicraft-marketplace`.
#
# Runs the server on 127.0.0.1 behind Caddy, as a throwaway user that owns
# nothing but /var/lib/intelicraft-marketplace, and backs the database up
# every day. See docs/deployment.md.
{
  config,
  lib,
  pkgs,
  ...
}:

let
  cfg = config.services.intelicraft-marketplace;

  name = "intelicraft-marketplace";
  exe = lib.getExe cfg.package;

  # Shared by the server and the backup job, so both are the same dynamic
  # user and own the same state directory.
  common = {
    DynamicUser = true;
    User = name;
    Group = name;
    StateDirectory = name;
    StateDirectoryMode = "0700";
    UMask = "0077";
    # WEBSITE_SESSION_SECRET, REGISTRY_WEBHOOK_SECRET and GITHUB_TOKEN.
    # systemd reads it as root; the service user never sees the file.
    EnvironmentFile = cfg.environmentFile;

    CapabilityBoundingSet = "";
    LockPersonality = true;
    # Rust needs no JIT.
    MemoryDenyWriteExecute = true;
    NoNewPrivileges = true;
    PrivateDevices = true;
    PrivateTmp = true;
    PrivateUsers = true;
    ProcSubset = "pid";
    ProtectClock = true;
    ProtectControlGroups = true;
    ProtectHome = true;
    ProtectHostname = true;
    ProtectKernelLogs = true;
    ProtectKernelModules = true;
    ProtectKernelTunables = true;
    ProtectProc = "invisible";
    ProtectSystem = "strict";
    RestrictAddressFamilies = [
      "AF_INET"
      "AF_INET6"
      "AF_UNIX"
    ];
    RestrictNamespaces = true;
    RestrictRealtime = true;
    RestrictSUIDSGID = true;
    SystemCallArchitectures = "native";
    SystemCallFilter = [
      "@system-service"
      "~@privileged"
    ];
  };

  backup = pkgs.writeShellScript "${name}-backup" ''
    set -eu
    backups="$STATE_DIRECTORY/backups"
    mkdir -p "$backups"
    ${exe} admin backup "$backups/marketplace-$(date -u +%Y%m%dT%H%M%SZ).sqlite"
    # Keep the newest ${toString cfg.backups.keep}; the names sort by time.
    ls -1 "$backups"/marketplace-*.sqlite \
      | sort -r \
      | tail -n +${toString (cfg.backups.keep + 1)} \
      | xargs -r rm -f --
  '';

  # `intelicraft-marketplace-admin stats`: the admin commands, run as the
  # service's user against its database.
  admin = pkgs.writeShellScriptBin "${name}-admin" ''
    exec ${config.systemd.package}/bin/systemd-run \
      --quiet --collect --wait --pipe \
      --property=DynamicUser=yes \
      --property=User=${name} \
      --property=Group=${name} \
      --property=StateDirectory=${name} \
      --property=StateDirectoryMode=0700 \
      --property=UMask=0077 \
      --property=EnvironmentFile=${cfg.environmentFile} \
      ${exe} admin "$@"
  '';
in
{
  options.services.intelicraft-marketplace = {
    enable = lib.mkEnableOption "the Intelicraft plugin marketplace server";

    package = lib.mkOption {
      type = lib.types.package;
      default = pkgs.callPackage ./package.nix { };
      defaultText = lib.literalExpression "pkgs.callPackage ./package.nix { }";
      description = "The intelicraft-marketplace package.";
    };

    domain = lib.mkOption {
      type = lib.types.str;
      default = "plugins.intelicraft.dev";
      description = ''
        The host name Caddy serves the API on. `https://<domain>` is the
        server's PUBLIC_URL: the audience plugin CI requests its token
        for, and the base of the index's download URLs.
      '';
    };

    port = lib.mkOption {
      type = lib.types.port;
      default = 8787;
      description = "The port the server listens on, on 127.0.0.1.";
    };

    environmentFile = lib.mkOption {
      type = lib.types.str;
      default = "/var/lib/secrets/intelicraft-marketplace.env";
      example = "/run/secrets/intelicraft-marketplace";
      description = ''
        A file of `NAME=value` lines with the secrets: WEBSITE_SESSION_SECRET
        (shared with the website), REGISTRY_WEBHOOK_SECRET and GITHUB_TOKEN.
        It may also set any other variable of the server and then wins over
        this module. Keep it outside the Nix store, readable by root only.
      '';
    };

    signingKeyFile = lib.mkOption {
      type = lib.types.str;
      default = "/var/lib/secrets/intelicraft-marketplace.key";
      description = ''
        The Ed25519 key that signs the index, made with
        `intelicraft-marketplace keygen`. It is handed to the service as a
        systemd credential, so it can stay readable by root only.
      '';
    };

    websiteOrigin = lib.mkOption {
      type = lib.types.str;
      default = "https://intelicraft.dev";
      description = ''
        The website's origin: where sessions are checked (`/api/session`),
        and the only origin allowed credentialed CORS and writes.
      '';
    };

    backups.keep = lib.mkOption {
      type = lib.types.ints.positive;
      default = 14;
      description = "How many daily database backups to keep.";
    };
  };

  config = lib.mkIf cfg.enable {
    environment.systemPackages = [ admin ];

    systemd.services.intelicraft-marketplace = {
      description = "Intelicraft plugin marketplace";
      wantedBy = [ "multi-user.target" ];
      wants = [ "network-online.target" ];
      after = [ "network-online.target" ];

      # Listens on 127.0.0.1 only; Caddy goes in front of it. The database
      # is $STATE_DIRECTORY/marketplace.sqlite, and the signing key is read
      # from $CREDENTIALS_DIRECTORY/signing-key.
      environment = {
        BIND = "127.0.0.1:${toString cfg.port}";
        PUBLIC_URL = "https://${cfg.domain}";
        WEBSITE_ORIGIN = cfg.websiteOrigin;
      };

      serviceConfig = common // {
        ExecStart = "${exe} serve";
        LoadCredential = [ "signing-key:${cfg.signingKeyFile}" ];
        Restart = "always";
        RestartSec = 5;
        MemoryMax = "512M";
      };
    };

    systemd.services.intelicraft-marketplace-backup = {
      description = "Back up the Intelicraft marketplace database";
      path = [
        pkgs.coreutils
        pkgs.findutils
      ];
      serviceConfig = common // {
        Type = "oneshot";
        ExecStart = backup;
      };
    };

    systemd.timers.intelicraft-marketplace-backup = {
      description = "Daily backup of the Intelicraft marketplace database";
      wantedBy = [ "timers.target" ];
      timerConfig = {
        OnCalendar = "daily";
        RandomizedDelaySec = "1h";
        Persistent = true;
      };
    };

    services.caddy.enable = lib.mkDefault true;
    services.caddy.virtualHosts.${cfg.domain}.extraConfig = ''
      encode zstd gzip
      reverse_proxy 127.0.0.1:${toString cfg.port} {
        # Exactly one address: the client as Caddy sees it. Install counts
        # and rate limits go by it.
        header_up X-Forwarded-For {client_ip}
      }
    '';
  };
}
