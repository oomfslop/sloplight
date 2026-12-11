fn main() {
    #[cfg(windows)]
    windows_tools::exit_with(windows_tools::end_stream_hotkey::run());
}
