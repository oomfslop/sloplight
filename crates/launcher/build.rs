fn main() {
    #[cfg(windows)]
    winresource::WindowsResource::new().set_icon("assets/moonlight.ico").compile().unwrap();
}
