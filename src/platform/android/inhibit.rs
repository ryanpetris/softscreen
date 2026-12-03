use std::sync::mpsc::Receiver;

/// Keeps the screen on while the option is on. The activity sets the window
/// flag itself because `AndroidApp::set_window_flags` waits for a write lock
/// that the event loop holds for reading while it dispatches events.
pub fn run(states: Receiver<bool>) {
    for active in states {
        keep_screen_on(active);
    }
    keep_screen_on(false);
}

fn keep_screen_on(on: bool) {
    let _ = super::with_activity(|env, activity| {
        env.call_method(
            activity,
            jni::jni_str!("keepScreenOn"),
            jni::jni_sig!("(Z)V"),
            &[on.into()],
        )
        .map(drop)
    });
}
