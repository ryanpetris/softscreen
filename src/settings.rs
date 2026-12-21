use std::fmt;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::Receiver;

use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use tempfile::NamedTempFile;
use tokio::sync::watch;

use crate::capture::AccessPolicy;
use crate::orientation::Orientation;
use crate::scale::Scale;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    #[default]
    Cast,
    Receive,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Layout {
    #[default]
    Framed,
    Immersive,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PlaybackMode {
    #[default]
    Balanced,
    Fast,
    Smooth,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    #[serde(skip_serializing_if = "Option::is_none")]
    role: Option<Role>,
    #[serde(
        deserialize_with = "load_receiver_name",
        skip_serializing_if = "Option::is_none"
    )]
    receiver_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    orientation: Option<Orientation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    scale: Option<Scale>,
    #[serde(skip_serializing_if = "Option::is_none")]
    layout: Option<Layout>,
    #[serde(skip_serializing_if = "Option::is_none")]
    playback: Option<PlaybackMode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    window_size: Option<[u32; 2]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stats: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    muted: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    volume: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    breakdown: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    audio_breakdown: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    inhibit: Option<bool>,
    #[serde(
        deserialize_with = "load_require_pin",
        skip_serializing_if = "Option::is_none"
    )]
    require_pin: Option<bool>,
    #[serde(
        deserialize_with = "load_saved_pin",
        serialize_with = "save_saved_pin",
        skip_serializing_if = "Option::is_none"
    )]
    saved_pin: Option<Pin>,
}

impl Settings {
    pub fn role(&self) -> Role {
        self.role.unwrap_or_default()
    }

    pub fn set_role(&mut self, role: Role) {
        self.role = Some(role);
    }

    pub fn orientation(&self) -> Orientation {
        self.orientation.unwrap_or_default()
    }

    pub fn set_orientation(&mut self, orientation: Orientation) {
        self.orientation = Some(orientation);
    }

    pub fn scale(&self) -> Scale {
        self.scale.unwrap_or_default()
    }

    pub fn set_scale(&mut self, scale: Scale) {
        self.scale = Some(scale);
    }

    pub fn layout(&self) -> Layout {
        self.layout.unwrap_or_default()
    }

    pub fn set_layout(&mut self, layout: Layout) {
        self.layout = Some(layout);
    }

    pub fn playback(&self) -> PlaybackMode {
        self.playback.unwrap_or_default()
    }

    pub fn set_playback(&mut self, playback: PlaybackMode) {
        self.playback = Some(playback);
    }

    pub fn stats(&self) -> bool {
        self.stats.unwrap_or_default()
    }

    pub fn set_stats(&mut self, stats: bool) {
        self.stats = Some(stats);
    }

    pub fn muted(&self) -> bool {
        self.muted.unwrap_or_default()
    }

    pub fn set_muted(&mut self, muted: bool) {
        self.muted = Some(muted);
    }

    pub fn volume(&self) -> f32 {
        self.volume.unwrap_or(1.0)
    }

    pub fn set_volume(&mut self, volume: f32) {
        self.volume = Some(volume);
    }

    pub fn breakdown(&self) -> bool {
        self.breakdown.unwrap_or_default()
    }

    pub fn set_breakdown(&mut self, breakdown: bool) {
        self.breakdown = Some(breakdown);
    }

    pub fn audio_breakdown(&self) -> bool {
        self.audio_breakdown.unwrap_or_default()
    }

    pub fn set_audio_breakdown(&mut self, audio_breakdown: bool) {
        self.audio_breakdown = Some(audio_breakdown);
    }

    pub fn inhibit(&self) -> bool {
        self.inhibit.unwrap_or(true)
    }

    pub fn set_inhibit(&mut self, inhibit: bool) {
        self.inhibit = Some(inhibit);
    }

    pub fn require_pin(&self) -> bool {
        self.require_pin.unwrap_or(true)
    }

    pub fn set_require_pin(&mut self, require_pin: bool) {
        self.require_pin = Some(require_pin);
    }

    pub fn window_size(&self) -> Option<[u32; 2]> {
        self.window_size
    }

    pub fn set_window_size(&mut self, size: [u32; 2]) {
        self.window_size = Some(size);
    }

    pub fn saved_pin(&self) -> Option<Pin> {
        self.saved_pin
    }

    pub fn load(path: Option<&Path>) -> Self {
        path.and_then(|path| fs::read_to_string(path).ok())
            .and_then(|data| toml::from_str(&data).ok())
            .unwrap_or_default()
    }
}

fn load_receiver_name<'de, D: Deserializer<'de>>(input: D) -> Result<Option<String>, D::Error> {
    Ok(toml::Value::deserialize(input)?.as_str().map(str::to_owned))
}

fn load_require_pin<'de, D: Deserializer<'de>>(input: D) -> Result<Option<bool>, D::Error> {
    Ok(toml::Value::deserialize(input)?.as_bool())
}

fn load_saved_pin<'de, D: Deserializer<'de>>(input: D) -> Result<Option<Pin>, D::Error> {
    Ok(toml::Value::deserialize(input)?
        .as_str()
        .and_then(Pin::parse))
}

fn save_saved_pin<S: Serializer>(pin: &Option<Pin>, output: S) -> Result<S::Ok, S::Error> {
    pin.as_ref().map(Pin::as_str).serialize(output)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Pin([u8; 6]);

impl Pin {
    pub fn parse(value: &str) -> Option<Self> {
        let digits: [u8; 6] = value.as_bytes().try_into().ok()?;
        digits
            .iter()
            .all(u8::is_ascii_digit)
            .then_some(Self(digits))
    }

    pub fn as_str(&self) -> &str {
        str::from_utf8(&self.0).unwrap()
    }

    fn random() -> Result<Self, ring::error::Unspecified> {
        let rng = SystemRandom::new();
        loop {
            let mut bytes = [0; 4];
            rng.fill(&mut bytes)?;
            if let Some(pin) = Self::from_sample(u32::from_ne_bytes(bytes)) {
                return Ok(pin);
            }
        }
    }

    fn from_sample(sample: u32) -> Option<Self> {
        const PIN_COUNT: u32 = 1_000_000;
        // Discard the partial final bucket so every PIN has equal probability.
        if sample >= (u32::MAX / PIN_COUNT) * PIN_COUNT {
            return None;
        }
        Self::parse(&format!("{:06}", sample % PIN_COUNT))
    }
}

impl fmt::Debug for Pin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Pin([redacted])")
    }
}

/// The receiver access controls for the lifetime of the app.
pub(crate) struct Access {
    device_name: String,
    pin: Pin,
    policy: watch::Sender<AccessPolicy>,
}

impl Access {
    pub fn new(
        settings: &Settings,
        device_name: String,
    ) -> Result<(Self, watch::Receiver<AccessPolicy>), ring::error::Unspecified> {
        let pin = match settings.saved_pin {
            Some(pin) => pin,
            None => Pin::random()?,
        };
        let name = settings.receiver_name.as_deref().unwrap_or(&device_name);
        let cleaned: String = name.chars().filter(|ch| !ch.is_control()).collect();
        let device_name = match cleaned.trim() {
            "" => "Softscreen".into(),
            name => name.into(),
        };
        let (policy, receiver) =
            watch::channel(AccessPolicy::new(settings.require_pin().then_some(pin)));
        Ok((
            Self {
                device_name,
                pin,
                policy,
            },
            receiver,
        ))
    }

    #[cfg(test)]
    pub fn test(name: &str, pin: Option<Pin>) -> Self {
        let settings = Settings {
            require_pin: Some(pin.is_some()),
            saved_pin: Some(pin.unwrap_or(Pin(*b"000000"))),
            ..Settings::default()
        };
        Self::new(&settings, name.into()).unwrap().0
    }

    pub fn device_name(&self) -> &str {
        &self.device_name
    }

    pub fn set_video_limits(
        &self,
        maximum: Option<crate::pairing::Resolution>,
        display: Option<crate::pairing::Resolution>,
    ) {
        self.policy.send_if_modified(|policy| {
            if policy.max_resolution == maximum && policy.display_resolution == display {
                return false;
            }
            policy.max_resolution = maximum;
            policy.display_resolution = display;
            true
        });
    }

    pub fn active_pin(&self) -> Option<Pin> {
        self.policy.borrow().pin()
    }

    pub fn set_required(&mut self, settings: &mut Settings, required: bool) {
        settings.set_require_pin(required);
        self.update_policy(required);
    }

    pub fn set_pin(&mut self, settings: &mut Settings, pin: Pin) {
        self.pin = pin;
        if settings.saved_pin.is_some() {
            settings.saved_pin = Some(pin);
        }
        self.update_policy(settings.require_pin());
    }

    pub fn new_pin(&mut self, settings: &mut Settings) -> Result<(), ring::error::Unspecified> {
        loop {
            let pin = Pin::random()?;
            if pin != self.pin {
                self.set_pin(settings, pin);
                return Ok(());
            }
        }
    }

    pub fn set_keep(&self, settings: &mut Settings, keep: bool) {
        settings.saved_pin = keep.then_some(self.pin);
    }

    fn update_policy(&self, required: bool) {
        self.policy
            .send_if_modified(|policy| policy.set_pin(required.then_some(self.pin)));
    }
}

pub fn save_changes(path: Option<PathBuf>, changes: Receiver<Settings>) {
    let Some(path) = path else { return };
    while let Ok(mut settings) = changes.recv() {
        while let Ok(newer) = changes.try_recv() {
            settings = newer;
        }
        if let Err(error) = save(&path, &settings) {
            eprintln!("Could not save settings: {error}");
        }
    }
}

fn save(path: &Path, settings: &Settings) -> Result<(), Box<dyn std::error::Error>> {
    let data = toml::to_string_pretty(settings)?;
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("Missing settings directory"))?;
    fs::create_dir_all(parent)?;
    let mut temp = NamedTempFile::new_in(parent)?;
    temp.write_all(data.as_bytes())?;
    temp.as_file().sync_all()?;
    temp.persist(path)?;
    #[cfg(unix)]
    fs::File::open(parent)?.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saves_explicit_defaults_and_omits_untouched_preferences() {
        let mut settings = toml::from_str::<Settings>("").unwrap();
        assert_eq!(settings.volume(), 1.0);
        assert!(settings.inhibit());
        assert!(toml::to_string_pretty(&settings).unwrap().is_empty());

        settings.set_volume(0.9);
        settings.set_volume(1.0);
        let mut orientation = settings.orientation();
        orientation.set_flip_vertical(true);
        orientation.set_flip_vertical(false);
        settings.set_orientation(orientation);

        let saved = toml::to_string_pretty(&settings).unwrap();
        let expected = "volume = 1.0\n[orientation]\nflip_vertical = false";
        assert_eq!(
            toml::from_str::<toml::Table>(&saved).unwrap(),
            toml::from_str::<toml::Table>(expected).unwrap()
        );
        assert_eq!(toml::from_str::<Settings>(&saved).unwrap(), settings);
    }

    #[test]
    fn preference_saves_preserve_only_a_configured_receiver_name() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        for configured in [None, Some("System Device"), Some("Living Room TV")] {
            let config = configured
                .map(|name| format!("receiver_name = \"{name}\"\n"))
                .unwrap_or_default();
            fs::write(&path, config).unwrap();
            let mut settings = Settings::load(Some(&path));
            let (access, _) = Access::new(&settings, "System Device".into()).unwrap();
            assert_eq!(access.device_name(), configured.unwrap_or("System Device"));

            settings.set_volume(0.5);
            save(&path, &settings).unwrap();
            let saved = fs::read_to_string(&path).unwrap();
            let values: toml::Table = toml::from_str(&saved).unwrap();
            assert_eq!(
                values
                    .get("receiver_name")
                    .map(|value| value.as_str().unwrap()),
                configured
            );
            assert_eq!(Settings::load(Some(&path)).volume(), 0.5);
        }
    }

    #[test]
    fn invalid_receiver_name_preserves_other_preferences() {
        let settings: Settings =
            toml::from_str("receiver_name = 123\nvolume = 0.5\nsaved_pin = \"012345\"").unwrap();
        assert_eq!(settings.receiver_name, None);
        assert_eq!(settings.volume(), 0.5);
        assert_eq!(settings.saved_pin, Pin::parse("012345"));
    }

    #[test]
    fn playback_modes_round_trip_and_default_to_balanced() {
        for (mode, name) in [
            (PlaybackMode::Fast, "fast"),
            (PlaybackMode::Balanced, "balanced"),
            (PlaybackMode::Smooth, "smooth"),
        ] {
            let mut settings = Settings::default();
            settings.set_playback(mode);
            let saved = toml::to_string(&settings).unwrap();
            assert!(saved.contains(&format!("playback = \"{name}\"")));
            assert_eq!(toml::from_str::<Settings>(&saved).unwrap(), settings);
        }

        let legacy = toml::from_str::<Settings>("volume = 0.5").unwrap();
        assert_eq!(legacy.playback(), PlaybackMode::Balanced);
        assert_eq!(legacy.volume(), 0.5);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        fs::write(&path, "playback = \"unknown\"\nvolume = 0.5").unwrap();
        assert_eq!(Settings::load(Some(&path)), Settings::default());
    }

    #[test]
    fn invalid_access_values_preserve_other_settings() {
        for invalid_pin in ["123456", "\"12345\"", "\"12345a\"", "\"1234567\"", "true"] {
            let settings = toml::from_str::<Settings>(&format!(
                "muted = true\nrequire_pin = \"false\"\nsaved_pin = {invalid_pin}"
            ))
            .unwrap();
            assert!(settings.muted());
            assert!(settings.require_pin());
            assert_eq!(settings.require_pin, None);
            assert!(settings.saved_pin.is_none());
        }
        let open =
            toml::from_str::<Settings>("require_pin = false\nsaved_pin = \"invalid\"").unwrap();
        assert!(!open.require_pin());
        assert!(open.saved_pin.is_none());
        let legacy = toml::from_str::<Settings>("volume = 0.5").unwrap();
        assert_eq!(legacy.volume(), 0.5);
        assert!(legacy.require_pin());
    }

    #[test]
    fn pin_sampling_keeps_leading_zeroes_and_discards_the_partial_bucket() {
        assert_eq!(Pin::from_sample(0).unwrap().as_str(), "000000");
        assert_eq!(Pin::from_sample(1234).unwrap().as_str(), "001234");
        assert_eq!(Pin::from_sample(4_293_999_999).unwrap().as_str(), "999999");
        assert!(Pin::from_sample(4_294_000_000).is_none());
        assert!(Pin::parse("\u{ff11}234").is_none());
    }

    #[test]
    fn settings_restart_with_open_policy_and_a_kept_pin() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings").join("config.toml");
        let mut settings = Settings::load(Some(&path));
        let (mut access, listener) = Access::new(&settings, "Test receiver".into()).unwrap();
        let pin = Pin::parse("000171").unwrap();
        access.set_pin(&mut settings, pin);
        access.set_keep(&mut settings, true);
        access.set_required(&mut settings, false);
        assert!(listener.borrow().pin().is_none());

        save(&path, &settings).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let permissions = fs::metadata(&path).unwrap().permissions();
            assert_eq!(permissions.mode() & 0o077, 0);
        }
        let mut settings = Settings::load(Some(&path));
        let (mut access, listener) = Access::new(&settings, "Test receiver".into()).unwrap();
        assert_eq!(settings.saved_pin, Some(pin));
        assert!(listener.borrow().pin().is_none());
        access.set_required(&mut settings, true);
        assert_eq!(access.active_pin(), Some(pin));
        access.new_pin(&mut settings).unwrap();
        save(&path, &settings).unwrap();
        assert_ne!(access.active_pin(), Some(pin));
        assert_eq!(Settings::load(Some(&path)).saved_pin, access.active_pin());
        access.set_keep(&mut settings, false);
        save(&path, &settings).unwrap();
        assert!(!fs::read_to_string(&path).unwrap().contains("saved_pin"));
    }

    #[test]
    fn display_changes_update_media_limits_without_invalidating_admission() {
        use crate::pairing::Resolution;

        let (access, mut listener) = Access::new(&Settings::default(), "Receiver".into()).unwrap();
        let initial = *listener.borrow_and_update();
        let gpu = Resolution::new(8192, 8192);
        let desktop = Resolution::new(3840, 2160);
        access.set_video_limits(gpu, desktop);
        assert!(listener.has_changed().unwrap());
        let updated = *listener.borrow_and_update();
        assert_eq!(updated.display_resolution, desktop);
        assert_eq!(updated.max_resolution, gpu);
        assert_eq!(updated.revision(), initial.revision());
        assert_eq!(updated.pin(), initial.pin());

        access.set_video_limits(gpu, desktop);
        assert!(!listener.has_changed().unwrap());
        access.set_video_limits(gpu, None);
        assert!(listener.has_changed().unwrap());
        assert_eq!(listener.borrow().display_resolution, None);
        assert_eq!(listener.borrow().max_resolution, gpu);
    }

    #[test]
    fn access_survives_listener_restarts_and_invalidates_old_policy() {
        let mut settings = Settings::default();
        let (mut access, mut listener) = Access::new(&settings, " Test receiver\n".into()).unwrap();
        assert_eq!(access.device_name(), "Test receiver");
        let initial = *listener.borrow_and_update();
        assert_eq!(initial.pin(), access.active_pin());
        assert!(initial.pin().is_some());

        access.set_required(&mut settings, false);
        access.set_required(&mut settings, true);
        let restarted_listener = listener.clone();
        assert_eq!(restarted_listener.borrow().pin(), initial.pin());
        assert_eq!(
            restarted_listener.borrow().revision(),
            initial.revision() + 2
        );

        access.new_pin(&mut settings).unwrap();
        assert_ne!(access.active_pin(), initial.pin());
        assert!(settings.saved_pin.is_none());
        assert_eq!(access.active_pin(), restarted_listener.borrow().pin());
    }
}
