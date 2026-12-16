# machine-locks-server

`cargo sqlx prepare --workspace` should be run after any changes to the queries
to have `sqlx` generate query metadata to use in building the project.

## Configuration

Environment variables can be used to configure properties of this server.
Alternatively, a `.env` file can be used. A `.env.example` file at the root of
this repository provides example values that can be used in a deployment.

Available variables:

- `DATABASE_URL`: A SQLite URL pointing to the desired database location. Upon
  starting the server, this file will be created if missing.
- `DEFAULT_TIMEOUT` _(optional)_: Default timeout for locks in seconds,
  defaulting to 7200s (2 hours).
- `SERVER_POLL_PERIOD` _(optional)_: The time in seconds the server holds open
  the HTTP long polling connection, defaulting to 30 seconds.
- `PORT` _(optional)_: Port for server to listen on, defaulting to 3000
- `RUST_LOG` _(optional)_: Log verbosity, one of:
  - error (default)
  - warn
  - info
  - debug
  - trace
  - off

    See [env_logger](https://docs.rs/env_logger/latest/env_logger/)
    documentation for more configuration options.
- `DISABLE_AUTH`: Set to `true` to disable authentication, otherwise the following
  environment variables must be supplied.
- `JWKS_URLS`: Comma-separated list of JWKS URLs containing the public keys the
  JWTs will be checked against
- `CLIENT_IDS`: Comma-separated list of valid client IDs for the JWTs (value in the
  `aud` claim)
- `ISSUER_URLS`: Comma-separated list of valid issuer URLs for the JWTs

## Deployment

Run a server ad-hoc with:

```bash
RUST_LOG=info nix run github:au-ts/machine-locks#server
```

Proxy port 3000.
