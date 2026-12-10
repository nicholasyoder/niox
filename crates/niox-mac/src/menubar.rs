//! The menu bar item: an `NSStatusItem` showing [`Status`], with a menu
//! to turn niox off and on, open the config, and quit. Everything here
//! runs on the main thread, in the `NSApplication` run loop `run` starts.

#![allow(unsafe_code)] // Objective-C: the menu's target class and its init.

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Bool, ProtocolObject, Sel};
use objc2::{
    AnyThread as _, DefinedClass as _, MainThreadMarker, MainThreadOnly, define_class, msg_send,
    sel,
};
use objc2_app_kit::{
    NSBezierPath, NSColor, NSControlStateValueOff, NSControlStateValueOn, NSImage, NSMenu,
    NSMenuDelegate, NSMenuItem, NSStatusBar, NSStatusItem, NSVariableStatusItemLength,
    NSWindingRule,
};
use objc2_foundation::{
    NSData, NSObject, NSObjectProtocol, NSPoint, NSRect, NSSize, NSString, ns_string,
};

use tracing::warn;

use crate::status::{Icon, Status};

/// What the menu asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// The menu is about to open: rebuild it.
    Opening,
    /// Turn niox off, or on.
    Toggle,
    /// Open the config in a text editor.
    Settings,
    /// Open the Accessibility pane of System Settings.
    Accessibility,
    Quit,
}

define_class!(
    /// The menu's delegate and every item's target. It forwards each
    /// action to the handler it was made with.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "NioxMenuTarget"]
    #[ivars = fn(Action)]
    #[derive(Debug)]
    struct Target;

    unsafe impl NSObjectProtocol for Target {}

    unsafe impl NSMenuDelegate for Target {
        #[unsafe(method(menuNeedsUpdate:))]
        fn menu_needs_update(&self, _menu: &NSMenu) {
            (self.ivars())(Action::Opening);
        }
    }

    impl Target {
        #[unsafe(method(toggle:))]
        fn toggle(&self, _sender: Option<&AnyObject>) {
            (self.ivars())(Action::Toggle);
        }

        #[unsafe(method(settings:))]
        fn settings(&self, _sender: Option<&AnyObject>) {
            (self.ivars())(Action::Settings);
        }

        #[unsafe(method(accessibility:))]
        fn accessibility(&self, _sender: Option<&AnyObject>) {
            (self.ivars())(Action::Accessibility);
        }

        #[unsafe(method(quit:))]
        fn quit(&self, _sender: Option<&AnyObject>) {
            (self.ivars())(Action::Quit);
        }
    }
);

impl Target {
    fn new(mtm: MainThreadMarker, handler: fn(Action)) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(handler);
        // SAFETY: NSObject's init, on a freshly allocated instance.
        unsafe { msg_send![super(this), init] }
    }
}

/// The status item and its menu. Removed from the menu bar when dropped.
#[derive(Debug)]
pub struct MenuBar {
    mtm: MainThreadMarker,
    item: Retained<NSStatusItem>,
    menu: Retained<NSMenu>,
    target: Retained<Target>,
    icons: Icons,
}

impl MenuBar {
    /// Adds the item to the menu bar. `handler` is called, on the main
    /// thread, with each [`Action`].
    pub fn new(mtm: MainThreadMarker, handler: fn(Action)) -> Self {
        let item = NSStatusBar::systemStatusBar().statusItemWithLength(NSVariableStatusItemLength);
        let menu = NSMenu::new(mtm);
        // Enabled by hand, so the status lines can be disabled.
        menu.setAutoenablesItems(false);
        let target = Target::new(mtm, handler);
        menu.setDelegate(Some(ProtocolObject::from_ref(&*target)));
        item.setMenu(Some(&menu));
        Self {
            mtm,
            item,
            menu,
            target,
            icons: Icons::new(),
        }
    }

    /// Shows `status` on the icon and its tooltip, and in the menu, with
    /// an item to open the Accessibility pane unless `permitted`.
    pub fn show(&self, status: &Status, permitted: bool) {
        let lines = status.lines();
        if let Some(button) = self.item.button(self.mtm) {
            let icon = status.icon();
            match self.icons.get(icon) {
                Some(image) => button.setImage(Some(image)),
                None => button.setTitle(ns_string!("niox")),
            }
            button.setToolTip(Some(&NSString::from_str(&lines.join("\n"))));
        }

        let menu = &self.menu;
        menu.removeAllItems();
        for line in &lines {
            menu.addItem(&self.item(line, None));
        }
        if !permitted {
            menu.addItem(&self.item(
                "Allow niox in Accessibility, then reopen it…",
                Some(sel!(accessibility:)),
            ));
        }
        menu.addItem(&NSMenuItem::separatorItem(self.mtm));
        let toggle = self.item("niox enabled", Some(sel!(toggle:)));
        toggle.setState(if status.enabled {
            NSControlStateValueOn
        } else {
            NSControlStateValueOff
        });
        menu.addItem(&toggle);
        menu.addItem(&self.item("Settings…", Some(sel!(settings:))));
        menu.addItem(&NSMenuItem::separatorItem(self.mtm));
        menu.addItem(&self.item("Quit niox", Some(sel!(quit:))));
    }

    /// A menu item calling `action` on the target, or a disabled one
    /// showing a line of status without an action.
    fn item(&self, title: &str, action: Option<Sel>) -> Retained<NSMenuItem> {
        // SAFETY: the action, if any, is one of Target's methods, which
        // take the sender as their one argument, and the target outlives
        // the menu's items (both are held by `self`).
        unsafe {
            let item = NSMenuItem::initWithTitle_action_keyEquivalent(
                NSMenuItem::alloc(self.mtm),
                &NSString::from_str(title),
                action,
                ns_string!(""),
            );
            if action.is_some() {
                item.setTarget(Some(&self.target));
            } else {
                item.setEnabled(false);
            }
            item
        }
    }
}

impl Drop for MenuBar {
    fn drop(&mut self) {
        NSStatusBar::systemStatusBar().removeStatusItem(&self.item);
    }
}

/// The highlight color of niox-session's focused icon (the stylesheet's
/// `ColorScheme-Highlight`), used as is rather than the accent color,
/// which can be gray.
const HIGHLIGHT: &str = "#3daee9";

/// niox-session's tray icons. All but the focused one are template
/// images, which macOS draws in the menu bar's color. A missing one (an
/// SVG macOS can't read) falls back to the title "niox".
#[derive(Debug)]
struct Icons {
    focused: Option<Retained<NSImage>>,
    normal: Option<Retained<NSImage>>,
    offline: Option<Retained<NSImage>>,
    disabled: Option<Retained<NSImage>>,
}

impl Icons {
    fn new() -> Self {
        Self {
            focused: focused(include_str!(
                "../../../dist/icons/niox-focused-symbolic.svg"
            )),
            normal: template(include_str!("../../../dist/icons/niox-symbolic.svg")),
            offline: template(include_str!(
                "../../../dist/icons/niox-offline-symbolic.svg"
            )),
            disabled: template(include_str!(
                "../../../dist/icons/niox-disabled-symbolic.svg"
            )),
        }
    }

    fn get(&self, icon: Icon) -> Option<&NSImage> {
        match icon {
            Icon::Focused => self.focused.as_deref(),
            Icon::Connected => self.normal.as_deref(),
            Icon::Offline => self.offline.as_deref(),
            Icon::Disabled => self.disabled.as_deref(),
        }
    }
}

/// A template image from one of the tray's symbolic SVGs. Their paths
/// take `currentColor` from a stylesheet meant for Plasma; a template
/// needs only their shape and opacity, so they're filled black.
fn template(svg: &str) -> Option<Retained<NSImage>> {
    let image = svg_image(&svg.replace("fill:currentColor", "fill:#000000"))?;
    image.setTemplate(true);
    Some(image)
}

/// The focused icon, as on Linux: the ring in the menu bar's text color
/// and the arrows in [`HIGHLIGHT`]. A template is drawn in one color, so
/// this is drawn by hand each time it's shown, in the menu bar's
/// appearance of the moment (light or dark).
fn focused(svg: &str) -> Option<Retained<NSImage>> {
    // The SVG's arrows alone, in the highlight color.
    let arrows = svg
        .replace(
            r#"class="ColorScheme-Text" style="fill:currentColor""#,
            r#"style="fill:none""#,
        )
        .replace(
            r#"class="ColorScheme-Highlight" style="fill:currentColor""#,
            &format!(r#"style="fill:{HIGHLIGHT}""#),
        );
    let arrows = svg_image(&arrows)?;
    let draw = RcBlock::new(move |rect: NSRect| -> Bool {
        // The SVG's ring: radii 7.5 and 6.1 about the center of its
        // 16×16 box, filled even-odd.
        let unit = rect.size.width / 16.0;
        let center = NSPoint::new(
            rect.origin.x + rect.size.width / 2.0,
            rect.origin.y + rect.size.height / 2.0,
        );
        let circle = |r: f64| {
            NSBezierPath::bezierPathWithOvalInRect(NSRect::new(
                NSPoint::new(center.x - r * unit, center.y - r * unit),
                NSSize::new(2.0 * r * unit, 2.0 * r * unit),
            ))
        };
        let ring = circle(7.5);
        ring.appendBezierPath(&circle(6.1));
        ring.setWindingRule(NSWindingRule::EvenOdd);
        NSColor::labelColor().setFill();
        ring.fill();
        arrows.drawInRect(rect);
        Bool::YES
    });
    Some(NSImage::imageWithSize_flipped_drawingHandler(
        NSSize::new(16.0, 16.0),
        false,
        &draw,
    ))
}

/// An image from SVG text, at the menu bar's icon size.
fn svg_image(svg: &str) -> Option<Retained<NSImage>> {
    let data = NSData::with_bytes(svg.as_bytes());
    let Some(image) = NSImage::initWithData(NSImage::alloc(), &data) else {
        warn!("macOS can't read a menu bar icon; showing the title instead");
        return None;
    };
    // The SVGs are 16×16, the size of menu bar icons.
    image.setSize(NSSize::new(16.0, 16.0));
    Some(image)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_icon_loads() {
        let icons = Icons::new();
        for icon in [
            Icon::Focused,
            Icon::Connected,
            Icon::Offline,
            Icon::Disabled,
        ] {
            let image = icons.get(icon).expect("an icon macOS can read");
            assert_eq!(image.isTemplate(), icon != Icon::Focused, "{icon:?}");
            assert!(image.isValid(), "{icon:?}");
        }
    }
}
