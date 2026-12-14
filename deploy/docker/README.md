# Palpo with Docker Compose

Compose defaults to `:latest`, reserved for the highest stable GitHub Release
designated as latest. Before the first stable release or to track main, set
`PALPO_IMAGE=ghcr.io/palpo-im/palpo:edge` (or `:main`) in `deploy/docker/.env`.
For production, pin the manifest digest from the release notes. See the
[image guide](../../docs/container-images.md) · [中文](../../docs/container-images.zh-CN.md).

Use Compose v2.23.1 or later in `deploy/docker`. Before changing an existing
installation, read [Upgrading](#upgrading).

For a new server, copy `.env.example` to `.env` and set
`PALPO_POSTGRES_PASSWORD` to a long random hex value. Choose a permanent
`server_name` in `palpo.toml` and configure both `well_known` addresses.
The proxies use one hostname for the Matrix server name and HTTPS origin.
If you delegate from another domain, serve Matrix discovery on that domain too.

## Choose one entry point

The default override publishes HTTP on `127.0.0.1:8008`. Explicit file
selection replaces this override with your proxy configuration.

| Setup | Command |
| --- | --- |
| Local HTTP | `docker compose up -d` |
| Caddy | `docker compose -f compose.yml -f compose.with-caddy.yml up -d` |
| Traefik | `docker compose -f compose.yml -f compose.with-traefik.yml up -d` |
| Existing Traefik | `docker compose -f compose.yml -f compose.for-traefik.yml up -d` |

For all proxies, set `PALPO_HOST` in `.env` to your public hostname without
a scheme or port. Point DNS at the proxy and make ports 80 and 443 reachable.
The bundled Traefik also needs `ACME_EMAIL`. The external Traefik example
expects an existing `traefik` network and a `letsencrypt` certificate resolver.

Use the same file selection for subsequent commands. To check a configuration
without starting services, replace `up -d` with `config --quiet`.
PostgreSQL is available on the internal network at `postgres:5432`.
Use a Palpo image that creates `/var/palpo/space` as the `palpo` user
before mounting a fresh volume. An older image may leave it owned by root.

## Upgrading

Earlier Compose files mounted paths outside the default storage root.
Recreating the old container can destroy the only copy of uploaded files.

1. With the original Compose files, find the Palpo container ID using
   `docker compose ps -q palpo` with your original file selection. Verify the
   storage backend and root, including environment overrides.
2. Stop writes and stop the old Palpo container without removing it. Back up
   PostgreSQL and the original volumes. For default filesystem storage, copy
   the entire root from the stopped container to a new, empty backup directory
   with `docker cp <container-id>:/var/palpo/space/. ./space-backup/`.
   Check for the expected `media/` tree and follow the
   [database upgrade guide](../../docs/UPGRADING.md).
3. Restore the backup contents to the new project's named volume `palpo-space`
   mounted at `/var/palpo/space`, keeping `media/` directly below the mount.
   Check that the image's `palpo` user has read and write access. Preserve proxy
   certificates separately if moving Caddy data to the new `caddy-data` volume.
4. Start Palpo and compare an existing download and thumbnail with their
   original hashes. Upload another file and verify it survives container
   recreation while keeping the named volume. Retain the original backups
   until these checks pass.
