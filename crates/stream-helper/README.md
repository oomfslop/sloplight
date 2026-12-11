# stream-helper

One stream in an SDL window, driven by the launcher: a JSON config on stdin, JSON events on stdout. The executable is `sloplight-stream`; run it as `sloplight-stream stream-helper`.

| | Decoding | Rendering |
| --- | --- | --- |
| macOS | VideoToolbox | Metal |
| Windows | D3D11VA, DXVA2, Vulkan Video | Direct3D 11, Vulkan |
| Linux | VA-API, Vulkan Video | Vulkan |

FFmpeg's software decoders are the fallback everywhere.

## Building

```sh
nix build .#stream-helper                                     # result/bin/sloplight-stream
nix develop -c cargo build --release -p stream-helper         # target/release/sloplight-stream
```

A launcher in the same folder uses it, and so does any other with `SLOPLIGHT_HELPER` or Settings → Advanced pointing at it.
