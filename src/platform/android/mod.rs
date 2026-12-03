pub(crate) mod clipboard;
pub(crate) mod inhibit;
pub(crate) mod send;
pub(crate) use send::cast_to;

use android_activity::AndroidApp;
use jni::{Env, JavaVM, objects::JObject, refs::Global};
use std::io;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use winit::event::KeyEvent;
use winit::event_loop::{ActiveEventLoop, EventLoop, EventLoopProxy};
use winit::keyboard::{Key, KeyCode, ModifiersState, PhysicalKey};
use winit::platform::android::EventLoopBuilderExtAndroid;
use winit::window::{Window, WindowAttributes};

use super::Shell;
use crate::capture::Event;

pub const SHELL: Shell = Shell::Mobile;
pub const PRESENT_MODE: wgpu::PresentMode = wgpu::PresentMode::Mailbox;
pub const SHORTCUT: ModifiersState = ModifiersState::CONTROL;

/// Whether Softscreen draws the window's rounded corners itself. The system
/// frames this window.
pub const ROUNDS_CORNERS: bool = false;

pub fn round_corners(_: &Window, _: bool) {}

static FOREGROUND: AtomicBool = AtomicBool::new(false);
static ACTIVITY: Mutex<Option<(AndroidApp, EventLoopProxy<Event>)>> = Mutex::new(None);

#[unsafe(no_mangle)]
fn android_main(app: AndroidApp) {
    let event_loop = EventLoop::with_user_event()
        .with_android_app(app.clone())
        .build()
        .expect("Android event loop");
    *ACTIVITY.lock().unwrap() = Some((app, event_loop.create_proxy()));
    send::observe_cast();
    if let Err(error) = crate::run(event_loop) {
        eprintln!("Softscreen: {error}");
    }
    ACTIVITY.lock().unwrap().take();
}

/// The activity keeps the receiver fullscreen while it has focus.
pub fn set_fullscreen(_: &Window, _: bool) {}

#[unsafe(no_mangle)]
extern "system" fn Java_dev_petris_softscreen_SoftscreenActivity_lifecycle(
    _: *mut jni::sys::JNIEnv,
    _: jni::sys::jclass,
    state: i32,
) {
    FOREGROUND.store(state == 1, Ordering::Relaxed);
    if let Some((_, proxy)) = &*ACTIVITY.lock().unwrap() {
        let _ = proxy.send_event(Event::Lifecycle(state));
    }
}

fn app() -> io::Result<AndroidApp> {
    ACTIVITY
        .lock()
        .unwrap()
        .as_ref()
        .map(|(app, _)| app.clone())
        .ok_or_else(|| io::Error::other("Activity closed"))
}

pub(crate) fn with_activity<T>(
    f: impl for<'a> FnOnce(&mut Env<'a>, &JObject<'_>) -> jni::errors::Result<T>,
) -> io::Result<T> {
    let app = app()?;
    // AndroidApp owns this global reference. Calling its methods directly also
    // resolves the Activity subclass on workers with a system class loader.
    let vm = unsafe { JavaVM::from_raw(app.vm_as_ptr().cast()) };
    vm.attach_current_thread(|env| {
        let raw = app.activity_as_ptr().cast();
        let activity = unsafe { env.as_cast_raw::<Global<JObject>>(&raw)? };
        f(env, &activity)
    })
    .map_err(io::Error::other)
}

pub fn foreground() -> bool {
    FOREGROUND.load(Ordering::Relaxed)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Keyboard {
    Hidden = 0,
    Text = 1,
    ReceivePin = 2,
    CastPin = 3,
}

pub(crate) fn set_keyboard(keyboard: Keyboard) -> io::Result<()> {
    with_activity(|env, activity| {
        env.call_method(
            activity,
            jni::jni_str!("setKeyboard"),
            jni::jni_sig!("(I)V"),
            &[(keyboard as i32).into()],
        )?
        .v()
    })
}

pub fn settings_path() -> Option<PathBuf> {
    app()
        .ok()?
        .internal_data_path()
        .map(|dir| dir.join("config.toml"))
}

pub(crate) fn device_name() -> String {
    with_activity(|env, activity| {
        let name = env
            .call_method(
                activity,
                jni::jni_str!("deviceName"),
                jni::jni_sig!("()Ljava/lang/String;"),
                &[],
            )?
            .l()?;
        env.cast_local::<jni::objects::JString>(name)?
            .try_to_string(env)
    })
    .unwrap_or_else(|_| "Softscreen".into())
}

pub(crate) fn identity_dir() -> io::Result<PathBuf> {
    with_activity(|env, activity| {
        let dir = env
            .call_method(
                activity,
                jni::jni_str!("getNoBackupFilesDir"),
                jni::jni_sig!("()Ljava/io/File;"),
                &[],
            )?
            .l()?;
        let path = env
            .call_method(
                &dir,
                jni::jni_str!("getAbsolutePath"),
                jni::jni_sig!("()Ljava/lang/String;"),
                &[],
            )?
            .l()?;
        let path = env.cast_local::<jni::objects::JString>(path)?;
        Ok(PathBuf::from(path.try_to_string(env)?).join("tls"))
    })
}

pub(crate) fn export_issuer_pem(pem: &[u8]) -> io::Result<()> {
    with_activity(|env, activity| {
        let bytes = env.byte_array_from_slice(pem)?;
        env.call_method(
            activity,
            jni::jni_str!("exportIssuer"),
            jni::jni_sig!("([B)V"),
            &[(&bytes).into()],
        )?
        .v()
    })
}

pub fn window_attributes(_: &ActiveEventLoop, attributes: WindowAttributes) -> WindowAttributes {
    attributes
}

/// Lets the activity replace the starting window after the first presentation.
pub(crate) fn show_window() -> io::Result<()> {
    with_activity(|env, activity| {
        env.set_field(
            activity,
            jni::jni_str!("presented"),
            jni::jni_sig!("Z"),
            true.into(),
        )
    })
}

pub fn unmodified_key(event: &KeyEvent) -> Key {
    match event.logical_key.as_ref() {
        Key::Character("C" | "\u{3}") => Key::Character("c".into()),
        Key::Character(s) if !s.chars().any(char::is_control) => event.logical_key.clone(),
        _ => match event.physical_key {
            PhysicalKey::Code(KeyCode::KeyC) => Key::Character("c".into()),
            PhysicalKey::Code(KeyCode::Equal | KeyCode::NumpadAdd) => Key::Character("+".into()),
            PhysicalKey::Code(KeyCode::Minus | KeyCode::NumpadSubtract) => {
                Key::Character("-".into())
            }
            PhysicalKey::Code(KeyCode::Digit0 | KeyCode::Numpad0) => Key::Character("0".into()),
            _ => event.logical_key.clone(),
        },
    }
}

pub(crate) fn copy_text(text: &str) -> Result<(), super::casting::Error> {
    Ok(with_activity(|env, activity| {
        let text = env.new_string(text)?;
        env.call_method(
            activity,
            jni::jni_str!("copyText"),
            jni::jni_sig!("(Ljava/lang/String;)V"),
            &[(&text).into()],
        )?
        .v()
    })?)
}

pub(crate) fn paste_text(_: &mut egui_winit::State) -> Result<String, super::casting::Error> {
    Ok(with_activity(|env, activity| {
        let text = env
            .call_method(
                activity,
                jni::jni_str!("pasteText"),
                jni::jni_sig!("()Ljava/lang/String;"),
                &[],
            )?
            .l()?;
        env.cast_local::<jni::objects::JString>(text)?
            .try_to_string(env)
    })?)
}

pub(crate) fn background_cast() -> Result<(), super::casting::Error> {
    Ok(with_activity(|env, activity| {
        env.call_method(
            activity,
            jni::jni_str!("backgroundCast"),
            jni::jni_sig!("()V"),
            &[],
        )?
        .v()
    })?)
}
