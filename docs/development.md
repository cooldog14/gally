# Contribute

Follow the [repository rules](../AGENTS.md) when changing the project. Use the [local setup guide](getting-started.md) to run it.

## Tests

```sh
cargo test
```

Runs unit, API, and client smoke tests (client smoke needs `node`). The
live-server stress suite is opt-in and needs a release build:

```sh
cargo build --release
cargo test --release --features stress --test stress
```

## Format and lint
From the repository root, run the format, lint, and release build checks:
```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo build --release
```

## CI

The [CI workflow](../.github/workflows/ci.yml) runs the application checks on push, pull requests, and manual dispatch on Linux. After they pass, it builds the image, validates Compose, and checks the running container's health endpoint. The stress suite is not run in CI. See [deployment](deployment.md#production-single-node-docker) for image publishing and tags.

## Image checks

```sh
docker build -t gally-uring:ci .
docker compose config --quiet
```

See [deployment.md](deployment.md) for running the deployment.
