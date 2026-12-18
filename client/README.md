# nimiq-client

The Nimiq node binary, `nimiq-client`. It runs a full, history or light node, and optionally a validator, configured
through a TOML file and command-line options.

See the [repository README](https://github.com/nimiq/core-rs-albatross#readme) for how to configure and run a node.

This crate is part of [Nimiq's Rust implementation](https://github.com/nimiq/core-rs-albatross) of the Albatross
protocol. Its version follows the releases of the Nimiq node.

## Building with jemalloc

The client uses the system allocator by default. The `jemalloc` feature replaces it with
[jemalloc](https://jemalloc.net), which roughly halves the memory a validator keeps resident under load:

```bash
cargo build --release --bin nimiq-client --features jemalloc
```

When installing, pass the same feature:

```bash
cargo install --path client/ --features jemalloc
```

## Documentation

The API documentation is available on [docs.rs](https://docs.rs/nimiq-client).

## License

Licensed under Apache License, Version 2.0, (http://www.apache.org/licenses/LICENSE-2.0).
