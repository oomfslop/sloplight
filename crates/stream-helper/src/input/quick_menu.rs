//! In-stream quick menu, drawn as a text overlay. While it is open it takes
//! the keyboard, gamepad buttons and mouse clicks instead of the host.

use std::sync::atomic::Ordering;

use moonlight_common::LiSendExecServerCmd;
use sdl3_sys::everything::*;

use super::{Input, add_timer, clipboard, is_running_desktop_environment};
use crate::config::Host;
use crate::overlay::{self, OverlayType};
use crate::session::{self, UserEvent};

#[derive(Clone, Copy, PartialEq)]
enum Page {
    Main,
    ServerCommands,
}

#[derive(Clone, Copy)]
enum Action {
    Resume,
    ToggleStats,
    ToggleFullscreen,
    ToggleMouseCapture,
    SendClipboard,
    FetchClipboard,
    OpenServerCommands,
    ExecuteServerCommand(u8),
    Back,
    Disconnect,
    QuitAppAndDisconnect,
}

pub struct QuickMenu {
    open: bool,
    page: Page,
    selected: usize,
    items: Vec<(String, Action)>,
    toast: String,
    toast_timer: SDL_TimerID,
    can_send_clipboard: bool,
    can_fetch_clipboard: bool,
    /// Empty unless the host lets us run them
    server_commands: Vec<String>,
}

impl QuickMenu {
    pub fn new(host: &Host) -> QuickMenu {
        let allowed = |permission| host.has_apollo_extensions && gamestream::apollo::has(host.apollo_permissions, permission);
        QuickMenu {
            open: false,
            page: Page::Main,
            selected: 0,
            items: Vec::new(),
            toast: String::new(),
            toast_timer: SDL_TimerID(0),
            can_send_clipboard: allowed(gamestream::apollo::CLIPBOARD_SET),
            can_fetch_clipboard: allowed(gamestream::apollo::CLIPBOARD_READ),
            server_commands: if allowed(gamestream::apollo::SERVER_CMD) { host.server_commands.clone() } else { Vec::new() },
        }
    }

    pub fn is_open(&self) -> bool {
        self.open
    }

    fn rebuild_items(&mut self) {
        self.items = match self.page {
            Page::Main => {
                let mut items = vec![("Resume".into(), Action::Resume), ("Performance stats".into(), Action::ToggleStats)];
                if is_running_desktop_environment() {
                    items.push(("Fullscreen".into(), Action::ToggleFullscreen));
                    items.push(("Mouse capture".into(), Action::ToggleMouseCapture));
                }
                if self.can_send_clipboard {
                    items.push(("Send clipboard to host".into(), Action::SendClipboard));
                }
                if self.can_fetch_clipboard {
                    items.push(("Get clipboard from host".into(), Action::FetchClipboard));
                }
                if !self.server_commands.is_empty() {
                    items.push(("Server commands...".into(), Action::OpenServerCommands));
                }
                items.push(("Disconnect".into(), Action::Disconnect));
                items.push(("Quit app and disconnect".into(), Action::QuitAppAndDisconnect));
                items
            }
            Page::ServerCommands => {
                let mut items: Vec<_> =
                    self.server_commands.iter().enumerate().map(|(i, command)| (command.clone(), Action::ExecuteServerCommand(i as u8))).collect();
                items.push(("Back".into(), Action::Back));
                items
            }
        };
        self.selected = self.selected.min(self.items.len().saturating_sub(1));
    }

    fn render(&self) {
        let mut text = String::new();
        if self.open {
            text += match self.page {
                Page::Main => "Quick menu  (Ctrl+Alt+Shift+\\)",
                Page::ServerCommands => "Server commands",
            };
            text += "\n\n";
            for (i, (label, _)) in self.items.iter().enumerate() {
                text += if i == self.selected { "> " } else { "  " };
                text += label;
                text += "\n";
            }
            text += "\nUp/Down select   Enter/A confirm   Esc/B back";
        }
        if !self.toast.is_empty() {
            if !text.is_empty() {
                text += "\n\n";
            }
            text += &self.toast;
        }

        if text.is_empty() {
            overlay::set_state(OverlayType::QuickMenu, false);
        } else {
            overlay::set_state(OverlayType::QuickMenu, true);
            overlay::update_text(OverlayType::QuickMenu, &text);
        }
    }

    fn move_selection(&mut self, delta: isize) {
        if self.items.is_empty() {
            return;
        }
        self.selected = (self.selected as isize + delta).rem_euclid(self.items.len() as isize) as usize;
        self.render();
    }

    fn cancel_toast_timer(&mut self) {
        if self.toast_timer.0 != 0 {
            unsafe { SDL_RemoveTimer(self.toast_timer) };
            self.toast_timer = SDL_TimerID(0);
        }
    }
}

impl Drop for QuickMenu {
    fn drop(&mut self) {
        self.cancel_toast_timer();
    }
}

impl Input {
    pub(super) fn toggle_quick_menu(&mut self) {
        if self.quick_menu.open {
            self.close_quick_menu();
        } else {
            self.open_quick_menu();
        }
    }

    fn open_quick_menu(&mut self) {
        info!("Opening quick menu");
        let menu = &mut self.quick_menu;
        menu.open = true;
        menu.page = Page::Main;
        menu.selected = 0;
        menu.toast.clear();
        menu.cancel_toast_timer();

        // Release any keys and gamepad buttons that are held down (including the
        // ones that make up the toggle combo), since their release events will be
        // consumed by the menu rather than being sent to the host.
        self.raise_all_keys();
        self.release_all_gamepad_buttons();

        self.quick_menu.rebuild_items();
        self.quick_menu.render();
    }

    fn close_quick_menu(&mut self) {
        if !self.quick_menu.open {
            return;
        }
        info!("Closing quick menu");
        self.quick_menu.open = false;
        self.quick_menu.items.clear();

        // Make sure nothing held while the menu was open gets stuck on the host
        self.raise_all_keys();
        self.release_all_gamepad_buttons();

        // Keeps the overlay visible if a toast is still pending, otherwise hides it
        self.quick_menu.render();
    }

    /// Shows a transient message in the menu overlay area. If the menu is
    /// not open, the message is displayed on its own and hidden after a short delay.
    pub(super) fn show_toast(&mut self, message: &str) {
        let menu = &mut self.quick_menu;
        menu.toast = message.into();
        menu.render();
        menu.cancel_toast_timer();
        menu.toast_timer = add_timer(2500, false);
    }

    pub(super) fn handle_toast_timer(&mut self, timer: SDL_TimerID) -> bool {
        let menu = &mut self.quick_menu;
        if timer.0 == 0 || timer.0 != menu.toast_timer.0 {
            return false;
        }
        menu.toast_timer = SDL_TimerID(0);
        menu.toast.clear();
        menu.render();
        true
    }

    /// Whether the menu took the event
    pub(super) fn handle_quick_menu_key_event(&mut self, event: &SDL_KeyboardEvent) -> bool {
        if !self.quick_menu.open {
            return false;
        }
        // Let the special key combos (including the one that toggles this menu)
        // through to the input handler so they keep working while the menu is open.
        if event.r#mod & SDL_KMOD_CTRL != 0 && event.r#mod & SDL_KMOD_ALT != 0 && event.r#mod & SDL_KMOD_SHIFT != 0 {
            return false;
        }
        // Consume key releases
        if !event.down {
            return true;
        }
        match event.key {
            SDLK_UP | SDLK_W => self.quick_menu.move_selection(-1),
            SDLK_DOWN | SDLK_S => self.quick_menu.move_selection(1),
            SDLK_RETURN | SDLK_RETURN2 | SDLK_KP_ENTER | SDLK_SPACE if !event.repeat => self.activate_quick_menu_selection(),
            SDLK_ESCAPE | SDLK_BACKSPACE if !event.repeat => self.go_back_in_quick_menu(),
            _ => {}
        }
        true
    }

    /// Whether the menu took the event
    pub(super) fn handle_quick_menu_gamepad_button_event(&mut self, event: &SDL_GamepadButtonEvent) -> bool {
        if !self.quick_menu.open {
            return false;
        }
        if !event.down {
            return true;
        }
        match SDL_GamepadButton(event.button as i32) {
            SDL_GAMEPAD_BUTTON_DPAD_UP => self.quick_menu.move_selection(-1),
            SDL_GAMEPAD_BUTTON_DPAD_DOWN => self.quick_menu.move_selection(1),
            SDL_GAMEPAD_BUTTON_SOUTH => self.activate_quick_menu_selection(),
            SDL_GAMEPAD_BUTTON_EAST => self.go_back_in_quick_menu(),
            _ => {}
        }
        true
    }

    fn go_back_in_quick_menu(&mut self) {
        let menu = &mut self.quick_menu;
        if menu.page == Page::Main {
            self.close_quick_menu();
            return;
        }
        menu.page = Page::Main;
        menu.selected = 0;
        menu.rebuild_items();
        menu.render();
    }

    fn activate_quick_menu_selection(&mut self) {
        let Some((label, action)) = self.quick_menu.items.get(self.quick_menu.selected).cloned() else { return };
        match action {
            Action::Resume => self.close_quick_menu(),
            Action::ToggleStats => {
                overlay::toggle_performance_overlay();
                self.close_quick_menu();
            }
            Action::ToggleFullscreen => {
                self.close_quick_menu();
                session::push_user_event(UserEvent::ToggleFullscreen, std::ptr::null_mut());
            }
            Action::ToggleMouseCapture => {
                self.close_quick_menu();
                self.set_capture_active(!self.is_capture_active());
            }
            Action::SendClipboard | Action::FetchClipboard => {
                self.close_quick_menu();
                let direction =
                    if matches!(action, Action::SendClipboard) { clipboard::Direction::ToHost } else { clipboard::Direction::FromHost };
                if let Some(message) = self.clipboard.sync(direction, true) {
                    self.show_toast(message);
                }
            }
            Action::OpenServerCommands => {
                let menu = &mut self.quick_menu;
                menu.page = Page::ServerCommands;
                menu.selected = 0;
                menu.rebuild_items();
                menu.render();
            }
            Action::ExecuteServerCommand(id) => {
                self.close_quick_menu();
                if LiSendExecServerCmd(id) {
                    self.show_toast(&format!("Running \"{label}\" on host"));
                } else {
                    self.show_toast("Couldn't send server command");
                }
            }
            Action::Back => self.go_back_in_quick_menu(),
            Action::Disconnect => {
                self.close_quick_menu();
                session::request_quit();
            }
            Action::QuitAppAndDisconnect => {
                self.close_quick_menu();
                session::QUIT_APP_REQUESTED.store(true, Ordering::Relaxed);
                session::request_quit();
            }
        }
    }
}
