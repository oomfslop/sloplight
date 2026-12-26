use std::path::Path;
use std::sync::Arc;
use std::sync::mpsc::Receiver;
use std::thread;
use std::time::Duration;

use ksni::blocking::TrayMethods;
use ksni::menu::StandardItem;
use ksni::{MenuItem, ToolTip};
use log::{info, warn};
use notify_rust::{Notification, NotificationHandle, NotificationResponse};

use super::{Icon, NAME, Toast, Update, open_page, open_ui, quit, restart, wait_for_stop};

struct Tray {
    icons: String,
    icon: Icon,
    tooltip: String,
}

fn get_icon_name(prefix: &str, icon: Icon) -> String {
    let name = match icon {
        Icon::Idle => "tray",
        Icon::Locked => "locked",
        Icon::Playing => "playing",
        Icon::Pausing => "pausing",
    };
    format!("{prefix}-{name}")
}

impl ksni::Tray for Tray {
    const MENU_ON_ACTIVATE: bool = true;

    fn id(&self) -> String {
        self.icons.clone()
    }

    fn title(&self) -> String {
        NAME.into()
    }

    fn icon_name(&self) -> String {
        get_icon_name(&self.icons, self.icon)
    }

    fn tool_tip(&self) -> ToolTip {
        ToolTip {
            title: self.tooltip.clone(),
            ..Default::default()
        }
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let create_item = |label: &str, activate: fn()| {
            StandardItem {
                label: label.into(),
                activate: Box::new(move |_| activate()),
                ..Default::default()
            }
            .into()
        };
        vec![
            create_item("Open Vibeshine", open_ui),
            MenuItem::Separator,
            create_item("Restart", restart),
            create_item("Quit", quit),
        ]
    }
}

fn show_toast(icons: &str, toast: &Toast) -> Option<Arc<NotificationHandle>> {
    let mut notification = Notification::new();
    notification
        .appname("tray-icon")
        .summary(toast.title)
        .body(&toast.text)
        .icon(&get_icon_name(icons, toast.icon));
    if toast.page.is_some() {
        notification.action("default", "Default");
    }
    let handle = notification
        .show()
        .inspect_err(|e| warn!("Couldn't show a notification: {e}"))
        .ok()?;
    let handle = Arc::new(handle);
    if let Some(page) = toast.page {
        let handle = handle.clone();
        // Ends once the notification is closed
        thread::spawn(move || {
            zbus::block_on(
                handle.wait_for_action_async(|response: &NotificationResponse| {
                    if matches!(response, NotificationResponse::Default) {
                        open_page(page);
                    }
                }),
            );
        });
    }
    Some(handle)
}

pub fn run(icons: &str, updates: &Receiver<Update>) {
    let mut attempt = 0;
    let tray = loop {
        let tray = Tray {
            icons: icons.into(),
            icon: Icon::Idle,
            tooltip: NAME.into(),
        };
        // The desktop's tray can start after us
        let builder = tray
            .assume_sni_available(true)
            // Flatpak refuses the name that tray icons normally have
            .disable_dbus_name(Path::new("/.flatpak-info").exists());
        match builder.spawn() {
            Ok(tray) => break tray,
            Err(e) => {
                attempt += 1;
                warn!("Failed to create system tray (attempt {attempt}): {e}");
            }
        }
        if wait_for_stop(updates, Duration::from_secs(2)) {
            return;
        }
        if attempt == 30 {
            warn!("Failed to create system tray after retries");
            return;
        }
    };
    info!("System tray created");
    let mut notification: Option<Arc<NotificationHandle>> = None;
    let close = |notification: Option<Arc<NotificationHandle>>| {
        if let Some(notification) = notification {
            zbus::block_on(notification.close_async());
        }
    };
    for update in updates {
        tray.update(|tray| {
            tray.icon = update.icon;
            tray.tooltip = update.tooltip;
        });
        close(notification.take());
        notification = show_toast(icons, &update.toast);
    }
    close(notification);
    tray.shutdown().wait();
}
