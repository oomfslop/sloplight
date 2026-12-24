fn main() {
    for tool in [
        "audio-info",
        "dxgi-info",
        "sloplight_launchables",
        "sunshine_end_stream_hotkey",
        "sunshinesvc",
    ] {
        windows_resource::compile_version_resource(tool);
    }
}
