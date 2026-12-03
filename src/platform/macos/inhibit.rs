use std::sync::mpsc::Receiver;

use objc2_core_foundation::CFString;
use objc2_io_kit::{
    IOPMAssertionCreateWithName, IOPMAssertionID, IOPMAssertionRelease, IOReturn,
    kIOPMAssertionLevelOn, kIOReturnSuccess,
};

/// A power management assertion that keeps the display awake until dropped.
struct Assertion(IOPMAssertionID);

impl Assertion {
    fn acquire() -> Result<Self, IOReturn> {
        let mut id = 0;
        let result = unsafe {
            IOPMAssertionCreateWithName(
                Some(&CFString::from_static_str("PreventUserIdleDisplaySleep")),
                kIOPMAssertionLevelOn,
                Some(&CFString::from_static_str("Keep screen awake")),
                &mut id,
            )
        };
        if result == kIOReturnSuccess {
            Ok(Self(id))
        } else {
            Err(result)
        }
    }
}

impl Drop for Assertion {
    fn drop(&mut self) {
        IOPMAssertionRelease(self.0);
    }
}

pub fn run(states: Receiver<bool>) {
    let mut assertion = None;
    while let Ok(running) = states.recv() {
        if running && assertion.is_none() {
            match Assertion::acquire() {
                Ok(held) => assertion = Some(held),
                Err(error) => eprintln!("Could not prevent display sleep: IOKit error {error:#x}"),
            }
        } else if !running {
            assertion = None;
        }
    }
}
