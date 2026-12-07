# Contributing to FerrumDesk

Thank you for contributing to **FerrumDesk**!

## Development Guidelines

1. **Maintain single-binary portability**: `ferrumd` must not introduce compile-time dynamic C library dependencies on display stacks (`libX11`, `libxcb`, `libdbus`, `libwayland-client`, `libpipewire`, `libdrm`). Prefer pure-Rust wire clients or runtime `dlopen` when interfacing with optional host libraries.
2. **Keep `fdp-protocol` and `fdp-client` cross-platform**: Both crates must compile cleanly on Windows, macOS, and Linux so **FerrumTerm** can embed them directly.
3. **Verify before opening a PR**:
   ```bash
   cargo fmt --all -- --check
   cargo clippy --workspace --all-targets -- -D warnings
   cargo test --workspace
   ```
4. **Verify dynamic linkage of `ferrumd`**:
   ```bash
   cargo build --release -p ferrumd
   ldd target/release/ferrumd
   ```
   Only standard base libraries (`libc`, `libm`, `libgcc_s`, `ld-linux`) should be dynamically linked.
