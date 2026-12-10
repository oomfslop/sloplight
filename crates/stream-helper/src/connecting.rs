use objc2::{MainThreadMarker, MainThreadOnly};
use objc2::rc::Retained;
use objc2_app_kit::{
    NSAppearance, NSAppearanceCustomization, NSAppearanceNameDarkAqua, NSAutoresizingMaskOptions, NSBox, NSBoxType, NSColor, NSFont, NSFontWeightMedium,
    NSLayoutConstraint, NSProgressIndicator, NSProgressIndicatorStyle, NSStackView, NSTextField, NSTitlePosition,
    NSUserInterfaceLayoutOrientation, NSView, NSWindow, NSWindowOrderingMode,
};
use objc2_foundation::{NSArray, NSSize, NSString};
use sdl3_sys::everything::*;

/// "Connecting…" over the stream while it reconnects; goes away when dropped
pub struct Placeholder(Retained<NSView>);

impl Drop for Placeholder {
    fn drop(&mut self) {
        self.0.removeFromSuperview();
    }
}

pub fn show(window: *mut SDL_Window) -> Option<Placeholder> {
    let mtm = MainThreadMarker::new()?;
    let ns_window = unsafe {
        SDL_GetPointerProperty(SDL_GetWindowProperties(window), SDL_PROP_WINDOW_COCOA_WINDOW_POINTER, std::ptr::null_mut())
    };
    let content = unsafe { ns_window.cast::<NSWindow>().as_ref() }?.contentView()?;

    let placeholder = NSBox::initWithFrame(NSBox::alloc(mtm), content.bounds());
    placeholder.setBoxType(NSBoxType::Custom);
    placeholder.setTitlePosition(NSTitlePosition::NoTitle);
    placeholder.setBorderWidth(0.0);
    placeholder.setContentViewMargins(NSSize::ZERO);
    placeholder.setFillColor(&NSColor::colorWithWhite_alpha(0.0, 0.5));
    placeholder.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable);

    let spinner = NSProgressIndicator::new(mtm);
    spinner.setStyle(NSProgressIndicatorStyle::Spinning);
    spinner.setAppearance(NSAppearance::appearanceNamed(unsafe { NSAppearanceNameDarkAqua }).as_deref());
    unsafe { spinner.startAnimation(None) };
    let label = NSTextField::labelWithString(&NSString::from_str("Connecting…"), mtm);
    label.setFont(Some(&NSFont::systemFontOfSize_weight(20.0, unsafe { NSFontWeightMedium })));
    label.setTextColor(Some(&NSColor::whiteColor()));
    let stack = NSStackView::stackViewWithViews(&NSArray::from_retained_slice(&[spinner.into_super(), label.into_super().into_super()]), mtm);
    stack.setOrientation(NSUserInterfaceLayoutOrientation::Vertical);
    stack.setSpacing(12.0);
    stack.setTranslatesAutoresizingMaskIntoConstraints(false);
    placeholder.addSubview(&stack);
    NSLayoutConstraint::activateConstraints(&NSArray::from_retained_slice(&[
        stack.centerXAnchor().constraintEqualToAnchor(&placeholder.centerXAnchor()),
        stack.centerYAnchor().constraintEqualToAnchor(&placeholder.centerYAnchor()),
    ]));

    content.addSubview_positioned_relativeTo(&placeholder, NSWindowOrderingMode::Above, None);
    Some(Placeholder(placeholder.into_super()))
}
