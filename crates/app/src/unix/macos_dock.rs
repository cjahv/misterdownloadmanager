//! AppKit's application tile and its Downloads in progress menu.
#![allow(unsafe_code)]

use crate::model::{Item, Status};
use mdm_engine::download::State;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Imp, Sel};
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSApplication, NSAutoresizingMaskOptions, NSBezierPath, NSColor, NSImage, NSMenu, NSMenuItem,
    NSView,
};
use objc2_foundation::{NSNumber, NSObject, NSPoint, NSRect, NSSize, NSString};
use std::cell::{Cell, RefCell};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Meter {
    Transfer(u8),
    Working,
}

fn meter(parts: impl Iterator<Item = (Option<u64>, u64, bool)>) -> Option<Meter> {
    let (mut done, mut total) = (0u128, 0u128);
    let mut active = false;
    for (size, downloaded, working) in parts {
        active = true;
        if let Some(size) = size.filter(|&size| size > 0 && !working) {
            done += u128::from(downloaded.min(size));
            total += u128::from(size);
        }
    }
    if total == 0 {
        return active.then_some(Meter::Working);
    }
    // An active download can have all its bytes before its final state arrives.
    Some(Meter::Transfer((done * 100 / total).min(99) as u8))
}

pub(super) struct Tile {
    icon: Retained<NSImage>,
    meter: Cell<Meter>,
}

pub(super) struct MenuTarget(egui::Context);

define_class!(
    // SAFETY: AppKit calls drawRect: on the main thread. The view uses NSView's initializer.
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[name = "MDMDownloadTile"]
    #[ivars = Tile]
    struct DownloadTile;

    impl DownloadTile {
        #[unsafe(method(drawRect:))]
        fn draw(&self, _: NSRect) {
            let tile = self.ivars();
            let bounds = self.bounds();
            tile.icon.drawInRect(bounds);
            let NSSize { width, height } = bounds.size;
            let track = NSRect::new(NSPoint::new(width * 0.21, height * 0.19), NSSize::new(width * 0.58, height * 0.075));
            NSColor::colorWithSRGBRed_green_blue_alpha(0.09, 0.11, 0.15, 0.92).setFill();
            let radius = track.size.height / 2.0;
            NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(track, radius, radius).fill();
            NSColor::whiteColor().setFill();
            match tile.meter.get() {
                Meter::Transfer(percent) if percent > 0 => {
                    let mut fill = track;
                    fill.size.width *= f64::from(percent) / 100.0;
                    let radius = radius.min(fill.size.width / 2.0);
                    NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(fill, radius, radius).fill();
                }
                Meter::Working => {
                    let dot = track.size.height * 0.48;
                    for center in [0.40, 0.50, 0.60] {
                        let origin = NSPoint::new(
                            track.origin.x + track.size.width * center - dot / 2.0,
                            track.origin.y + (track.size.height - dot) / 2.0,
                        );
                        NSBezierPath::bezierPathWithOvalInRect(NSRect::new(origin, NSSize::new(dot, dot))).fill();
                    }
                }
                Meter::Transfer(_) => {}
            }
        }
    }
);

define_class!(
    // SAFETY: NSObject has no subclassing requirements. The target lives in the main-thread Dock state.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "MDMDockDownloadAction"]
    #[ivars = MenuTarget]
    struct DownloadAction;

    impl DownloadAction {
        #[unsafe(method(mdmOpenDownload:))]
        fn open(&self, sender: &NSMenuItem) {
            if let Some(id) = sender.representedObject().and_then(|id| id.downcast::<NSNumber>().ok()) {
                request(Request::Download(id.unsignedLongLongValue()));
            } else {
                request(Request::Main);
            }
            self.ivars().0.request_repaint();
        }
    }
);

#[derive(Clone, Copy)]
pub(crate) enum Request {
    Reopen,
    Download(u64),
    Main,
}

#[derive(Default)]
struct Dock {
    view: Option<Retained<DownloadTile>>,
    count: usize,
    visible: bool,
    menu_attempted: bool,
    menu_target: Option<Retained<DownloadAction>>,
    entries: Vec<(u64, String)>,
    next_refresh: Option<Instant>,
}

thread_local! {
    static DOCK: RefCell<Dock> = RefCell::new(Dock::default());
    static REQUEST: Cell<Option<Request>> = const { Cell::new(None) };
}

fn request(action: Request) {
    REQUEST.set(Some(action));
}

pub(super) fn reopen() {
    request(Request::Reopen);
}

pub(crate) fn take_request() -> Option<Request> {
    REQUEST.take()
}

pub(crate) fn active(item: &Item) -> bool {
    item.status == Status::Downloading && item.live.is_some()
}

pub(crate) fn update(ctx: &egui::Context, items: &[Item], visible: bool) {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let app = NSApplication::sharedApplication(mtm);
    DOCK.with_borrow_mut(|dock| {
        if !dock.menu_attempted
            && let Some(delegate) = app.delegate()
        {
            dock.menu_attempted = true;
            let delegate: &AnyObject = delegate.as_ref();
            let class = delegate.class();
            let selector = sel!(applicationDockMenu:);
            // SAFETY: this is the optional NSApplicationDelegate method with the receiver,
            // its selector and NSApplication argument, returning an autoreleased NSMenu.
            // Leave any implementation supplied by the event loop intact.
            let installed = class.instance_method(selector).is_none()
                && unsafe {
                    let imp = std::mem::transmute::<
                        extern "C-unwind" fn(&AnyObject, Sel, &NSApplication) -> *mut NSMenu,
                        Imp,
                    >(dock_menu);
                    objc2::ffi::class_addMethod(
                        std::ptr::from_ref(class).cast_mut(),
                        selector,
                        imp,
                        c"@@:@".as_ptr(),
                    )
                    .as_bool()
                };
            if installed {
                let target = DownloadAction::alloc(mtm).set_ivars(MenuTarget(ctx.clone()));
                // SAFETY: NSObject's init on the freshly allocated subclass.
                dock.menu_target = Some(unsafe { msg_send![super(target), init] });
            } else {
                tracing::warn!("The application delegate already provides a Dock menu");
            }
        }

        let now = Instant::now();
        if dock.visible == visible
            && let Some(next) = dock.next_refresh.filter(|&next| now < next)
        {
            if dock.count > 0 {
                ctx.request_repaint_after(next - now);
            }
            return;
        }
        let visibility_changed = dock.visible != visible;
        dock.visible = visible;
        dock.next_refresh = Some(now + Duration::from_millis(250));
        // Keep task IDs on the menu items themselves since the menu can outlive this snapshot.
        dock.entries.clear();
        if visible {
            dock.entries.extend(
                items
                    .iter()
                    .rev()
                    .filter(|item| active(item))
                    .map(|item| (item.id, crate::i18n::os_text(&item.file_name))),
            );
        }
        let count = dock.entries.len();
        let next = meter(
            items
                .iter()
                .filter(|item| visible && active(item))
                .map(|item| {
                    let working = item.snap.as_ref().is_some_and(|snap| {
                        matches!(snap.state, State::Verifying | State::Merging)
                    });
                    (item.size, item.downloaded, working)
                }),
        );
        if !visibility_changed
            && dock.count == count
            && dock.view.as_ref().map(|view| view.ivars().meter.get()) == next
        {
            return;
        }
        let tile = app.dockTile();
        dock.count = count;
        let badge = (count > 1).then(|| NSString::from_str(&count.to_string()));
        tile.setBadgeLabel(badge.as_deref());
        match next {
            None => {
                tile.setContentView(None);
                dock.view = None;
            }
            Some(meter) => {
                if dock.view.is_none()
                    && let Some(icon) = app.applicationIconImage()
                {
                    let view = DownloadTile::alloc(mtm).set_ivars(Tile {
                        icon,
                        meter: Cell::new(meter),
                    });
                    let rect = NSRect::new(NSPoint::ZERO, tile.size());
                    // SAFETY: NSView's designated initializer with its frame and our initialized ivars.
                    let view: Retained<DownloadTile> =
                        unsafe { msg_send![super(view), initWithFrame: rect] };
                    view.setAutoresizingMask(
                        NSAutoresizingMaskOptions::ViewWidthSizable
                            | NSAutoresizingMaskOptions::ViewHeightSizable,
                    );
                    dock.view = Some(view);
                }
                if let Some(view) = &dock.view {
                    view.ivars().meter.set(meter);
                    tile.setContentView(Some(view));
                }
            }
        }
        tile.display();
    });
}

extern "C-unwind" fn dock_menu(_: &AnyObject, _: Sel, _: &NSApplication) -> *mut NSMenu {
    let Some(mtm) = MainThreadMarker::new() else {
        return std::ptr::null_mut();
    };
    DOCK.with_borrow(|dock| {
        let Some(target) = dock
            .menu_target
            .as_ref()
            .filter(|_| !dock.entries.is_empty())
        else {
            return std::ptr::null_mut();
        };
        let menu = NSMenu::new(mtm);
        menu.setAutoenablesItems(false);
        let add = |label: &str, id: Option<u64>| {
            // SAFETY: target is retained in DOCK and implements the selector.
            let item = unsafe {
                NSMenuItem::initWithTitle_action_keyEquivalent(
                    mtm.alloc(),
                    &NSString::from_str(label),
                    Some(sel!(mdmOpenDownload:)),
                    objc2_foundation::ns_string!(""),
                )
            };
            unsafe {
                item.setTarget(Some(target));
                if let Some(id) = id {
                    item.setRepresentedObject(Some(&NSNumber::numberWithUnsignedLongLong(id)));
                }
            }
            menu.addItem(&item);
        };
        add(
            crate::i18n::tc("menu", "Show Mister Download Manager"),
            None,
        );
        menu.addItem(&NSMenuItem::separatorItem(mtm));
        for (id, name) in &dock.entries {
            add(name, Some(*id));
        }
        Retained::autorelease_return(menu)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dock_meter_uses_bytes_and_reserves_final_completion() {
        assert_eq!(meter([].into_iter()), None);
        assert_eq!(
            meter([(Some(100), 100, false), (Some(400), 100, false)].into_iter()),
            Some(Meter::Transfer(40))
        );
        assert_eq!(
            meter([(Some(5), 10, false)].into_iter()),
            Some(Meter::Transfer(99))
        );
        assert_eq!(
            meter(
                [
                    (None, 10, false),
                    (Some(50), 50, true),
                    (Some(100), 30, false)
                ]
                .into_iter()
            ),
            Some(Meter::Transfer(30))
        );
        for part in [(None, 10, false), (Some(10), 10, true), (Some(0), 0, false)] {
            assert_eq!(meter([part].into_iter()), Some(Meter::Working));
        }
    }
}
