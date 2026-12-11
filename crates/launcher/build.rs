fn main() {
    #[cfg(windows)]
    winresource::WindowsResource::new().set_icon("../../client/app/moonlight.ico").compile().unwrap();
}
