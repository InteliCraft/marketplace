# Deployment

The server runs as a systemd service on NixOS, on `127.0.0.1` behind
Caddy. This repository ships the package (`nix/package.nix`) and the
module (`nix/module.nix`); the host needs no flakes.

What the module sets up:

- `intelicraft-marketplace.service`: the server, as a dynamic user that
  owns only `/var/lib/intelicraft-marketplace`, hardened like the host's
  other services and with `MemoryDenyWriteExecute`.
- A Caddy site for the domain, with `encode zstd gzip` and a reverse proxy
  to the server. Caddy gets the certificate.
- `intelicraft-marketplace-backup.timer`: a daily backup of the database.
- `intelicraft-marketplace-admin`, a command for the operator.

## 1. Secrets

Two files, outside the Nix store and readable by root only. systemd reads
them; the service's user never sees the files themselves.

### The environment file

`/var/lib/secrets/intelicraft-marketplace.env`:

```sh
# The service secret of the website's /api/session. The same value as
# WEBSITE_SESSION_SECRET in the website's environment file.
WEBSITE_SESSION_SECRET=…
# The secret of the InteliCraft/plugins webhook (step 4).
REGISTRY_WEBHOOK_SECRET=…
# A fine-grained GitHub token with read-only access to public
# repositories. It is only there for the API's rate limit.
GITHUB_TOKEN=github_pat_…
```

```sh
install -m 600 /dev/null /var/lib/secrets/intelicraft-marketplace.env
$EDITOR /var/lib/secrets/intelicraft-marketplace.env
```

Make a secret with `openssl rand -hex 32`.

The module sets the rest: `BIND`, `PUBLIC_URL` (`https://<domain>`) and
`WEBSITE_ORIGIN`. The signing key reaches the server as a systemd
credential, so leave `SIGNING_KEY_FILE` out of the file. A variable set in
the file wins over the module. All variables are listed in
[marketplace-api.md](marketplace-api.md#server-settings).

### The website's secret, not an OAuth app

The marketplace has no GitHub OAuth app, no login and no sessions of its
own. The website (`https://intelicraft.dev`) owns those. The marketplace
only asks the website who a session cookie belongs to, and proves that it
may ask with `WEBSITE_SESSION_SECRET`. So:

- the value must be the same in both services' environment files;
- when it is changed, change it in both and restart both. While they
  differ, the website answers 403 and the rating API answers
  503 `accounts_unavailable`; the index and downloads are unaffected;
- it is never sent to browsers and never logged.

The browser's cookie (`__Secure-intelicraft_session`,
`Domain=intelicraft.dev`) reaches `plugins.intelicraft.dev` because that is
a subdomain. `WEBSITE_ORIGIN` must be exactly the origin the website's
pages are served from: it is the only origin allowed to read the rating API
with credentials and to write to it.

### The signing key

The index is signed with an Ed25519 key. Make it once:

```sh
nix-build https://github.com/InteliCraft/marketplace/archive/<tag>.tar.gz -A package
./result/bin/intelicraft-marketplace keygen /var/lib/secrets/intelicraft-marketplace.key
```

```text
wrote /var/lib/secrets/intelicraft-marketplace.key
public key: <base64>
key id:     <16 hex digits>
```

The file is created with mode 600, and `keygen` never replaces an existing
file. The **public key** goes into the editor
(`crates/plugin-host/src/marketplace/keys.rs`); the key id is how a
signature names the key.

Keep a copy of the key file somewhere safe. If it is lost, every released
editor refuses the index until an update trusts a new key. To rotate: add
the new public key to the editor, release it, wait until that release is
in use, then swap the key file and restart the service.

## 2. The NixOS configuration

`/etc/nixos/services/intelicraft-marketplace.nix`:

```nix
{ ... }:

let
  # The marketplace's own NixOS module, pinned to a tag. To update: change
  # the tag, then put the output of
  #   nix-prefetch-url --unpack <url>
  # (converted with `nix hash convert --hash-algo sha256 --to sri`) in sha256.
  marketplace = builtins.fetchTarball {
    url = "https://github.com/InteliCraft/marketplace/archive/v0.1.0.tar.gz";
    sha256 = "sha256-…";
  };
in
{
  imports = [ (marketplace + "/module.nix") ];

  services.intelicraft-marketplace = {
    enable = true;
    domain = "plugins.intelicraft.dev";
    # port = 8787;
    environmentFile = "/var/lib/secrets/intelicraft-marketplace.env";
    # signingKeyFile = "/var/lib/secrets/intelicraft-marketplace.key";
    # websiteOrigin = "https://intelicraft.dev";
  };
}
```

Add it to the `imports` of `/etc/nixos/services/default.nix`, then:

```sh
cp -a /etc/nixos /root/nixos-backup-$(date +%F)
nixos-rebuild test      # builds the server with the host's nixpkgs; try it first
nixos-rebuild switch
```

The package is built on the host by its own nixpkgs' Rust (1.94 or newer).
A deploy of a new version is: bump the tag and the hash, `nixos-rebuild
switch`.

| Option | Default | |
| --- | --- | --- |
| `enable` | `false` | |
| `domain` | `plugins.intelicraft.dev` | The Caddy site; `https://<domain>` is `PUBLIC_URL`. |
| `port` | `8787` | On `127.0.0.1`. |
| `environmentFile` | `/var/lib/secrets/intelicraft-marketplace.env` | The secrets. |
| `signingKeyFile` | `/var/lib/secrets/intelicraft-marketplace.key` | The index signing key. |
| `websiteOrigin` | `https://intelicraft.dev` | `WEBSITE_ORIGIN`. |
| `backups.keep` | `14` | Daily backups kept. |
| `package` | built from this repository | |

With flakes, the same module is `nixosModules.default` and the package
`packages.<system>.default`.

### DNS and proxies

`plugins.intelicraft.dev` needs an A/AAAA record to the host, and ports 80
and 443 open, so that Caddy can get its certificate.

The module's Caddy site passes the client's address on as
`X-Forwarded-For`; install counts and rate limits go by it. If another
proxy or CDN stands in front of Caddy, tell Caddy to trust it
(`servers { trusted_proxies … }` in Caddy's global options). Otherwise
every request counts as coming from that proxy.

## 3. First start

```sh
systemctl status intelicraft-marketplace
journalctl -u intelicraft-marketplace -f
curl -i https://plugins.intelicraft.dev/healthz
curl -s https://plugins.intelicraft.dev/v1/index.json
```

On start the server reads the registry (`InteliCraft/plugins`) and pins
each plugin's repository id. A plugin shows up in the index once it has a
published version. Releases from before the server existed are brought in
by hand, once:

```sh
intelicraft-marketplace-admin import-release hello-toolwindow v0.2.1
```

This runs every publish check but the CI token; the release must have a
build-provenance attestation. From then on plugin CI publishes its own
releases with `POST /v1/publish`.

## 4. The registry webhook

On `InteliCraft/plugins`, under Settings › Webhooks › Add webhook:

| Field | Value |
| --- | --- |
| Payload URL | `https://plugins.intelicraft.dev/v1/hooks/registry` |
| Content type | `application/json` |
| Secret | the value of `REGISTRY_WEBHOOK_SECRET` |
| SSL verification | enabled |
| Events | Just the push event |

GitHub sends a `ping` when the webhook is created; the server answers 204.
After that, a merged registry change is live within seconds. A delivery
that fails loses nothing: the server also syncs when it starts and once a
day. There is no cron anywhere, on GitHub or on the host.

## 5. Operating it

`intelicraft-marketplace-admin` runs the admin commands as the service's
user, against the live database:

```sh
intelicraft-marketplace-admin stats
intelicraft-marketplace-admin hide <id>              # out of the index; `unhide` puts it back
intelicraft-marketplace-admin yank <id> <version>
intelicraft-marketplace-admin verify-owner <login>   # in addition to the registry's owners.toml
intelicraft-marketplace-admin import-release <id> <tag>
```

The running server picks the change up within a minute.

When the registry sync refuses a plugin, because its repository was
deleted and created again, the reason is in the log and in the plugin's
`sync_error` column. The plugin stays out of the index until the registry
names the original repository again.

### Backups

`intelicraft-marketplace-backup.timer` runs daily and writes a consistent
copy of the live database (SQLite's `VACUUM INTO`, taken without stopping
the server) to

```text
/var/lib/intelicraft-marketplace/backups/marketplace-<UTC time>.sqlite
```

keeping the newest 14. With `DynamicUser`, the real directory is
`/var/lib/private/intelicraft-marketplace`.

```sh
systemctl start intelicraft-marketplace-backup     # one now
systemctl list-timers intelicraft-marketplace-backup
ls -l /var/lib/private/intelicraft-marketplace/backups
```

These backups live on the same disk as the database. Copy them off the
host as well, along with the signing key.

To restore:

```sh
systemctl stop intelicraft-marketplace
cd /var/lib/private/intelicraft-marketplace
rm -f marketplace.sqlite-wal marketplace.sqlite-shm
cp backups/marketplace-<UTC time>.sqlite marketplace.sqlite
systemctl start intelicraft-marketplace    # systemd fixes the ownership
```

The database holds what cannot be rebuilt: ratings and install counts.
Plugins and versions could be re-created from the registry and
`import-release`, but would lose their provenance.

## Settings without NixOS

The server is one binary and a directory. Set the variables from
[marketplace-api.md](marketplace-api.md#server-settings) (`SIGNING_KEY_FILE`
included), run `intelicraft-marketplace serve` behind a TLS-terminating
reverse proxy on the same host, and have the proxy set `X-Forwarded-For` to
the client's address. The server believes that header only from loopback.
