# Arvo + Inertia v2 Starter

Minimal full-stack reference application combining Mo's pure-Mo `Web.Router` + `HttpServer` transport (`lib/web.mo`, `lib/http-server.mo`) and the pure-Mo `arvo` package (`packages/arvo/src/*.mo` via [`mo.toml`](mo.toml)) with Inertia v2, React 19, TypeScript, Tailwind CSS v4, and Vite. Production runs the Mo binary, the application and Arvo sources, and the built assets. It does not need Node.

## Architecture Demonstrated

- **Pure-Mo `Web.Router` routing (`main.mo` + `routes.mo`):** `scope("/bills", ...)`, `scope("/imports", ...)`, confined `static_dir("/assets", "public/assets", ...)`, explicit `AppError` status mapping, and optional/required `Routes.authenticate` checks.
- **App-level auth & CSRF (`Arvo.Auth`, `Arvo.Session`, `Arvo.Csrf`, `Arvo.Cookie`):** 2-email household allowlist, scrypt password hashing, AES-256-GCM sealed cookies backed by revocable SQLite `arvo_sessions` rows (storing only SHA-256 token digests), and `@inertiajs/react`-compatible `XSRF-TOKEN` / `X-XSRF-TOKEN` double-submit verification.
- **Inertia v2 protocol (`Arvo.Inertia`, `Arvo.Flash`, `Arvo.Changeset`):** Vite dev HMR shell vs production `manifest.json` SHA-256 asset versioning, `409 Conflict` + `X-Inertia-Location` on version mismatch, `X-Inertia-Partial-Data` partial reloads, XSS-escaped `data-page` JSON, and sealed one-hop flash validation errors across `303 See Other` redirects.
- **Multipart uploads, migrations & audit trail (`Arvo.Form`, `Arvo.Migrations`, `Arvo.Audit`):** Bounded `multipart/form-data` CSV import, checksum-verified `_arvo_migrations`, ULID-ordered `arvo_events` audit snapshots, and optimistic concurrency (`version` column + `Audit.ensure_updated`).
- **Zero-socket end-to-end testing (`Arvo.WebTest` + `Web.handle`):** Full browser cookie jar, CSRF, Inertia HTML/JSON, static `ETag`/`304`, and session revocation test suite running in memory in milliseconds:

```sh
mo test examples/arvo-starter/main.mo
```

## Development (`mo run --watch` + `vite`)

Run the Vite HMR server in one terminal:

```sh
cd examples/arvo-starter/frontend
npm install
npm run dev
```

Run `mo run --watch` in a second terminal with `VITE_DEV_URL` pointing at Vite:

```sh
mkdir -p /tmp/arvo-starter-data/public/assets
ARVO_SECRET_KEY="$(openssl rand -hex 32)" \
ARVO_INSECURE_COOKIES=1 \
VITE_DEV_URL="http://127.0.0.1:5173" \
MO_PORT=8080 \
  mo run examples/arvo-starter/main.mo --watch --root /tmp/arvo-starter-data --state-dir /tmp/arvo-starter-data
```

Saving any `.mo` file recompiles and restarts the Mo server automatically; saving any `.tsx` file hot-reloads via Vite React Refresh.

## Production (`vite build` + single-binary `mo run`)

Build the fingerprinted frontend bundle once during CI/deploy. Ship the starter `.mo` files and `mo.toml` alongside `packages/arvo/`, including its `mo.toml` and `src/`. Preserve their relative layout so `../../packages/arvo` resolves from the starter, or adjust the path in the starter manifest. From the repository root:

```sh
(cd examples/arvo-starter/frontend && npm ci && npm run build)

mkdir -p /var/lib/arvo-starter
cp -R examples/arvo-starter/public /var/lib/arvo-starter/

ARVO_SECRET_KEY="$(cat /etc/arvo/secret.hex)" \
ARVO_ALLOWLIST="ada@household.local,grace@household.local" \
MO_BIND=127.0.0.1 \
MO_PORT=8080 \
  mo run examples/arvo-starter/main.mo \
    --root /var/lib/arvo-starter \
    --state-dir /var/lib/arvo-starter
```
