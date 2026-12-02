# Contributing

Issues and pull requests are welcome. For significant changes, open an issue
first to discuss the approach. Please report security vulnerabilities privately
as described in [SECURITY.md](SECURITY.md).

## Development

Install Rust, Cargo, a C compiler and the Rust `rustfmt` and `clippy`
components. From the repository root, run:

```sh
cargo fmt --all -- --check
cargo clippy --locked --all-targets
cargo test --locked
cargo build --release --locked
```

Update tests and documentation when behavior changes. Before opening a pull
request, describe the problem, the change and how you tested it. Do not include
credentials, private project data or local database files in issues, logs or
commits.
