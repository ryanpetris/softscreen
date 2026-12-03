use std::sync::mpsc::Receiver;

use windows::Win32::System::Power::{
    ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED, SetThreadExecutionState,
};

pub fn run(states: Receiver<bool>) {
    while let Ok(running) = states.recv() {
        let flags = if running {
            ES_CONTINUOUS | ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED
        } else {
            ES_CONTINUOUS
        };
        if unsafe { SetThreadExecutionState(flags) }.0 == 0 {
            eprintln!("Could not set the display and sleep inhibition state");
        }
    }
    unsafe { SetThreadExecutionState(ES_CONTINUOUS) };
}
