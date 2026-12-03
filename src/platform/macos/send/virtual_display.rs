use objc2::rc::{Allocated, Retained};
use objc2::runtime::{AnyClass, AnyObject, Bool};
use objc2::{msg_send, sel};
use objc2_core_graphics::{
    CGBeginDisplayConfiguration, CGCancelDisplayConfiguration, CGCompleteDisplayConfiguration,
    CGConfigureDisplayMirrorOfDisplay, CGConfigureDisplayOrigin, CGConfigureOption,
    CGDisplayBounds, CGDisplayIsInMirrorSet, CGDisplayMirrorsDisplay, CGError, CGMainDisplayID,
    CGRectGetMaxX,
};
use objc2_foundation::{NSArray, NSSize, ns_string};

use super::{active_displays, overlap, pixel_size};
use crate::platform::casting::Error;

struct Classes {
    descriptor: &'static AnyClass,
    settings: &'static AnyClass,
    mode: &'static AnyClass,
    display: &'static AnyClass,
}

impl Classes {
    fn load() -> Option<Self> {
        let descriptor = AnyClass::get(c"CGVirtualDisplayDescriptor")?;
        let settings = AnyClass::get(c"CGVirtualDisplaySettings")?;
        let mode = AnyClass::get(c"CGVirtualDisplayMode")?;
        let display = AnyClass::get(c"CGVirtualDisplay")?;

        // Private selectors can change independently of the class names.
        for setter in [
            sel!(setVendorID:),
            sel!(setProductID:),
            sel!(setSerialNum:),
            sel!(setMaxPixelsWide:),
            sel!(setMaxPixelsHigh:),
        ] {
            descriptor.verify_sel::<(u32,), ()>(setter).ok()?;
        }
        descriptor
            .verify_sel::<(&AnyObject,), ()>(sel!(setName:))
            .ok()?;
        descriptor
            .verify_sel::<(&AnyObject,), ()>(sel!(setQueue:))
            .ok()?;
        descriptor
            .verify_sel::<(NSSize,), ()>(sel!(setSizeInMillimeters:))
            .ok()?;
        mode.verify_sel::<(u32, u32, f64), *mut AnyObject>(sel!(initWithWidth:height:refreshRate:))
            .ok()?;
        settings
            .verify_sel::<(&AnyObject,), ()>(sel!(setModes:))
            .ok()?;
        display
            .verify_sel::<(&AnyObject,), *mut AnyObject>(sel!(initWithDescriptor:))
            .ok()?;
        display
            .verify_sel::<(&AnyObject,), Bool>(sel!(applySettings:))
            .ok()?;
        display.verify_sel::<(), u32>(sel!(displayID)).ok()?;
        Some(Self {
            descriptor,
            settings,
            mode,
            display,
        })
    }
}

pub(super) fn available() -> bool {
    Classes::load().is_some()
}

pub(super) struct VirtualDisplay {
    _display: Retained<AnyObject>,
    pub id: u32,
}

impl VirtualDisplay {
    pub fn create() -> Result<Self, Error> {
        let classes =
            Classes::load().ok_or("This macOS version cannot create a virtual display")?;
        let serial = u32::from_ne_bytes(
            ring::rand::generate::<[u8; 4]>(&ring::rand::SystemRandom::new())
                .map_err(|_| "Could not assign a virtual display serial number")?
                .expose(),
        )
        .max(1);
        // CoreGraphics retains the descriptor's queue. The display stays online
        // while this session owns the object returned by initWithDescriptor:.
        unsafe {
            let descriptor: Retained<AnyObject> = msg_send![classes.descriptor, new];
            let queue = dispatch2::DispatchQueue::new("softscreen.virtual-display", None);
            let _: () = msg_send![&descriptor, setQueue: &*queue];
            let _: () = msg_send![&descriptor, setName: ns_string!("Softscreen")];
            let _: () = msg_send![&descriptor, setVendorID: 0x5353u32];
            let _: () = msg_send![&descriptor, setProductID: 1u32];
            let _: () = msg_send![&descriptor, setSerialNum: serial];
            if classes
                .descriptor
                .verify_sel::<(u32,), ()>(sel!(setSerialNumber:))
                .is_ok()
            {
                let _: () = msg_send![&descriptor, setSerialNumber: serial];
            }
            let _: () = msg_send![&descriptor, setMaxPixelsWide: 1920u32];
            let _: () = msg_send![&descriptor, setMaxPixelsHigh: 1080u32];
            let _: () = msg_send![&descriptor, setSizeInMillimeters: NSSize::new(508.0, 285.75)];
            let mode: Allocated<AnyObject> = msg_send![classes.mode, alloc];
            let mode: Option<Retained<AnyObject>> =
                msg_send![mode, initWithWidth: 1920u32, height: 1080u32, refreshRate: 60.0f64];
            let mode = mode.ok_or("CoreGraphics refused the virtual display mode")?;
            let settings: Retained<AnyObject> = msg_send![classes.settings, new];
            let _: () = msg_send![&settings, setModes: &*NSArray::from_slice(&[&*mode])];
            let display: Allocated<AnyObject> = msg_send![classes.display, alloc];
            let display: Option<Retained<AnyObject>> =
                msg_send![display, initWithDescriptor: &*descriptor];
            let display = display.ok_or("CoreGraphics could not create a virtual display")?;
            let applied: bool = msg_send![&display, applySettings: &*settings];
            let id: u32 = msg_send![&display, displayID];
            if !applied || id == 0 {
                return Err("CoreGraphics could not activate the virtual display".into());
            }
            Ok(Self {
                _display: display,
                id,
            })
        }
    }

    pub fn extend(&self) -> Result<bool, Error> {
        let mirrored = CGDisplayMirrorsDisplay(self.id) != 0;
        if self.id == CGMainDisplayID() || (!mirrored && CGDisplayIsInMirrorSet(self.id)) {
            return Err("macOS made the virtual display primary".into());
        }
        let displays = active_displays().ok_or("Could not read the desktop layout")?;
        let bounds = CGDisplayBounds(self.id);
        let others = displays
            .iter()
            .copied()
            .filter(|&id| id != self.id)
            .map(|id| CGDisplayBounds(id));
        if !mirrored && !others.clone().any(|other| overlap(bounds, other) > 0.0) {
            return Ok(displays.contains(&self.id)
                && displays.len() > 1
                && pixel_size(bounds, self.id) == Some((1920, 1080)));
        }
        let rightmost = others
            .max_by(|a, b| CGRectGetMaxX(*a).total_cmp(&CGRectGetMaxX(*b)))
            .ok_or("No desktop is available to extend")?;
        let mut config = std::ptr::null_mut();
        // Change only the session's display, keeping the existing desktop layout.
        unsafe {
            if CGBeginDisplayConfiguration(&mut config) != CGError::Success {
                return Err("Could not configure the extended desktop".into());
            }
            if mirrored && CGConfigureDisplayMirrorOfDisplay(config, self.id, 0) != CGError::Success
            {
                CGCancelDisplayConfiguration(config);
                return Err("Could not disable mirroring for the virtual display".into());
            }
            if CGConfigureDisplayOrigin(
                config,
                self.id,
                CGRectGetMaxX(rightmost) as i32,
                rightmost.origin.y as i32,
            ) != CGError::Success
            {
                CGCancelDisplayConfiguration(config);
                return Err("Could not place the virtual display beside the desktop".into());
            }
            if CGCompleteDisplayConfiguration(config, CGConfigureOption::ForSession)
                != CGError::Success
            {
                return Err("Could not apply the extended desktop configuration".into());
            }
        }
        // WindowServer publishes the committed geometry asynchronously.
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use objc2_core_graphics::CGDisplayIsOnline;
    use std::time::{Duration, Instant};

    fn wait_for(check: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !check() {
            assert!(
                Instant::now() < deadline,
                "WindowServer did not update the display list"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    #[test]
    #[ignore = "creates a display in the logged-in macOS desktop"]
    fn virtual_display_is_independent_and_released() {
        let main = CGMainDisplayID();
        let physical: Vec<_> = active_displays()
            .unwrap()
            .into_iter()
            .map(|id| (id, CGDisplayBounds(id)))
            .collect();
        let display = VirtualDisplay::create().unwrap();
        let id = display.id;
        assert_ne!(id, main);
        wait_for(|| CGDisplayIsOnline(id));
        wait_for(|| display.extend().unwrap());
        assert!(!CGDisplayIsInMirrorSet(id));
        let bounds = CGDisplayBounds(id);
        assert_eq!(pixel_size(bounds, id), Some((1920, 1080)));
        assert!(active_displays().unwrap().contains(&id));
        for (other, original) in &physical {
            assert_eq!(CGDisplayBounds(*other), *original);
            assert_eq!(overlap(bounds, *original), 0.0);
        }
        drop(display);
        wait_for(|| !CGDisplayIsOnline(id));
    }
}
