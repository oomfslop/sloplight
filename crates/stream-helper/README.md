# stream-helper

The Rust replacement for the C++ streaming helper (`moonlight stream-helper`):
one stream in an SDL window, driven by the launcher over the same stdin/stdout
JSON contract. The executable is `sloplight-stream`; run it as
`sloplight-stream stream-helper`. The C++ helper stays the default until this
one reaches parity.

## Build

```sh
nix build .#stream-helper          # result/bin/sloplight-stream
nix develop --command cargo build --release -p stream-helper   # target/release/sloplight-stream
```

Plain `cargo build` needs the dev shell: it provides the patched SDL3, FFmpeg 8
(with the Metal patch), libopus, pkg-config and libclang (for the FFmpeg bindings).

## Using it from the launcher

Point the launcher at the binary, either with the environment variable

```sh
SLOPLIGHT_HELPER=$PWD/target/release/sloplight-stream sloplight
```

or with the helper path in the launcher's settings (`helper_path`).
