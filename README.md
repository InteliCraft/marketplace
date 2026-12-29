# Intelicraft marketplace

The server behind <https://plugins.intelicraft.dev>: the signed plugin
index the editor reads, counted downloads, publishing from plugin CI, and
ratings for users signed in on <https://intelicraft.dev>.

It is an API only. Plugin packages stay on GitHub releases; accounts,
sign-in and sessions belong to the website. The server keeps a SQLite
database of plugins, versions, ratings and install counts, and builds
`index.json` from it.

```text
plugin CI ──OIDC token + tag──► plugins.intelicraft.dev ◄──webhook── InteliCraft/plugins
                                 │  SQLite: plugins, versions,          (entries, owners)
                                 │  ratings, install counts
editor ──GET /v1/index.json (+ .sig)
editor ──GET /v1/download/<id>/<version> ──302──► GitHub release asset
browser (intelicraft.dev) ──cookie──► rating API ──► intelicraft.dev/api/session
```

## The API in brief

[docs/marketplace-api.md](docs/marketplace-api.md) is the contract: status
codes, error codes, CORS, the signature format and the settings.

| Endpoint | For | What it does |
| --- | --- | --- |
| `GET /v1/index.json` | the editor | The plugin index, schema 2 (`plugin_manifest::index`), with an ETag. |
| `GET /v1/index.json.sig` | the editor | Its detached Ed25519 signature: `ed25519 <key-id> <base64>`. |
| `GET /v1/download/<id>/<version>` | the editor | Counts an install (once per IP, version and day) and redirects to the GitHub asset. |
| `POST /v1/publish` | plugin CI | Publishes a release. Needs a GitHub Actions OIDC token of the plugin's repository for the tag, a valid package and a build-provenance attestation. |
| `POST /v1/yank` | plugin CI | Withdraws a version. |
| `POST /v1/hooks/registry` | GitHub | The `InteliCraft/plugins` push webhook; re-reads the registry. |
| `GET /v1/me` | the website | The signed-in user's profile and ratings. |
| `PUT`, `DELETE /v1/plugins/<id>/rating` | the website | Sets (1 to 5 stars) or removes the user's rating. |
| `DELETE /v1/me` | the website | Erases the user's ratings; called before an account is deleted. |
| `GET /healthz` | monitoring | `ok`. |

How the pieces hold together:

- **The index is signed.** The server serves `index.json` and its signature
  from one snapshot that is swapped atomically. The editor pins the public
  key and refuses an index it did not sign.
- **Only a plugin's repository can publish it.** The registry sync pins the
  numeric id of each plugin's GitHub repository when it first sees the
  entry. A publish needs a token GitHub issued to a workflow of that
  repository, running for the tag being published. Renames are followed; a
  repository created again under an old name is refused.
- **Releases are immutable.** A version that exists is never replaced;
  sending the same asset again is a no-op, so CI can retry.
- **The server holds no accounts.** For each request of the rating API it
  forwards the website's session cookie, and nothing else, to the website's
  `/api/session` and believes only that answer. Nothing is cached, so
  signing out holds at once. When the website cannot answer, the rating
  API says 503 and everything else keeps working.
- **Install counts keep no IPs.** Only a salted hash is stored, and the
  salt lives in memory for a day.

## Layout

| Path | What |
| --- | --- |
| `src/main.rs` | The `intelicraft-marketplace` binary: `serve`, `keygen`, `admin`. |
| `src/config.rs` | Settings from the environment. |
| `src/db.rs`, `migrations/` | The SQLite database (WAL) and its embedded migrations. |
| `src/routes/` | The HTTP API: `public` (index, downloads), `ci` (publish, yank), `hooks`, `account` (ratings), `cors`. |
| `src/index.rs`, `src/signing.rs` | Building `index.json`; the snapshot and its signature. |
| `src/oidc.rs` | GitHub Actions OIDC tokens, checked against the cached JWKS. |
| `src/publish.rs`, `src/package.rs` | The publish checks: release, asset, manifest, attestation. |
| `src/registry.rs` | Syncing with `InteliCraft/plugins`; pinning repository ids. |
| `src/session.rs` | Asking the website who a session cookie belongs to. |
| `src/installs.rs` | Deduplicated install counting. |
| `src/github.rs` | The GitHub API client. |
| `src/background.rs` | The sync at startup and daily, and the index refresh. |
| `src/admin.rs` | The operator's commands. |
| `nix/` | The package and the NixOS module. |
| `tests/` | Integration tests against stand-ins for GitHub and the website. |

## Local development

You need Rust 1.94 or newer.

```sh
cargo test                                   # everything, against wiremock and a temporary database
cargo clippy --all-targets -- -D warnings
cargo fmt --check
cargo deny check                             # needs cargo-deny
```

To run the server by hand:

```sh
cargo run -- keygen dev.key                  # prints the public key and its id
PUBLIC_URL=http://127.0.0.1:8787 \
WEBSITE_ORIGIN=http://localhost:4321 \
WEBSITE_SESSION_SECRET=dev-secret \
REGISTRY_WEBHOOK_SECRET=dev-hook \
SIGNING_KEY_FILE=dev.key \
cargo run -- serve

curl -i http://127.0.0.1:8787/v1/index.json
curl    http://127.0.0.1:8787/v1/index.json.sig
```

On start the server reads the real registry (`InteliCraft/plugins`) from
GitHub; set `GITHUB_TOKEN` if you run into the anonymous rate limit. The
database is `marketplace.sqlite` in the working directory unless
`DATABASE_URL` or `STATE_DIRECTORY` says otherwise. `RUST_LOG=debug` logs
more.

The operator's commands work on the same database:

```sh
cargo run -- admin stats
cargo run -- admin import-release hello-toolwindow v0.2.1   # publish an existing release; the attestation is still required
cargo run -- admin hide <id>          # and `unhide`
cargo run -- admin yank <id> <version>
cargo run -- admin verify-owner <login>
cargo run -- admin backup backup.sqlite
```

A running server picks their changes up within a minute.

The shared types (`plugin.toml`, the index) come from the editor's
`plugin-manifest` crate, pinned by git tag in `Cargo.toml`. After moving
the tag, update its hash in `nix/package.nix` as the comment there says.

## Deployment

[docs/deployment.md](docs/deployment.md): the NixOS module, the secrets,
the signing key, the registry webhook and backups.

## Licence

Licensed under either of [Apache-2.0](LICENSE-APACHE) or [MIT](LICENSE-MIT), at your option.
