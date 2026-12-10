// ponytail: no overlay drawing yet; the status line goes to the log until the overlay is ported
pub fn show_status_update(text: Option<&str>) {
    match text {
        Some(text) => info!("Status overlay: {}", text.replace('\n', " / ")),
        None => info!("Status overlay hidden"),
    }
}

pub fn toggle_performance_overlay() {
    info!("Performance overlay toggled (not drawn yet)");
}
