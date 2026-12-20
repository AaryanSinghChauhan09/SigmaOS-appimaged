# SigmaOS-appimaged

AppImage desktop integration daemon for SigmaOS — registers, launches, and manages AppImage applications.

- **Category:** Desktop/UI
- **Engine:** app_runtime
- **Language:** Rust

## Usage

```sh
sigmaos-appimaged <command>
```

`appimage.rs` handles type-1/type-2 detection, squashfs offset parsing, and desktop-entry generation.

## Build & Test

```sh
cargo build
cargo test
```

Tests follow AAA pattern (`tests/integration_test.rs`).

Part of the SigmaOS multi-repository component ecosystem.

## See Also

- [SigmaOS](https://github.com/AaryanSinghChauhan09/SigmaOS) — fleet connector and registry
