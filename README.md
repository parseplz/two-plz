This repository contains HTTP/2 parser used by the ParsePlz organisation.

## Testing

Run the client and server integration suites (requires `cargo-nextest`):

```sh
cargo nextest run --workspace
```

## HTTP/2 conformance tests

Run the upstream `h2spec` 2.1.1 suite against the clear-text server:

```sh
./ci/conformance.sh
```

Run the same conformance suite in a Linux x86_64 Docker container:

```sh
./ci/conformance-docker.sh
```

The conformance script builds `examples/h2spec_server.rs`, listens on
`127.0.0.1:5928`, and writes a JUnit report to
`artifacts/h2spec.junit.xml`. The GitHub Actions workflow posts that report as a
pull request comment. Docker is required only for `./ci/conformance-docker.sh`.
