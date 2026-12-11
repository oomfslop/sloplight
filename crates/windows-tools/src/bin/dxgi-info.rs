fn main() {
    #[cfg(windows)]
    windows_tools::exit_with(windows_tools::dxgi_info::run());
}
