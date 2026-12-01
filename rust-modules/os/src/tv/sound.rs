//! Which sound output the television is playing through (`tv_speaker`, `bt_soundbar`, ...), as
//! everything outside the port sees it. The bus call itself is the port's (`webos::sound_output`);
//! this is the vocabulary it answers in, the parse, and the one door callers go through.
//!
//! **Blocking.** One platform round trip, so [`output`] must run on a worker, never on the frame
//! thread; it asserts that itself (`plx_base::task::assert_may_block`). The playback engine reads
//! it from the Load thread, once per PCM Load, only on a stack whose lead follows the output
//! (`liblxa`, `audiosink_new`; see `plx_play_feed::pcm_lead::pcm_lead_plan`); other stacks never ask.
//!
//! **Not a bounded wait.** The call has a 300 ms budget; the bus registration before it and the
//! unregistration after it do not (`webos::ls2`), so a wedged luna hub delays the caller by as long
//! as the hub takes, not by 300 ms.

/// What the platform's settings service said. [`parse_output`] owns the reading of it.
pub enum Reply { NoPlatform, Unavailable, Reply(String) }

/// The active sound output's name as the firmware spells it, or `None` when there is no platform,
/// the call failed, or the answer was not one. Blocks.
pub fn output() -> Option<String> {
    read(super::services().identity.sound_output, parse_output)
}

pub fn active_output() -> Option<String> {
    read(super::services().identity.active_sound_output, parse_active_output)
}

fn read(hook: impl FnOnce() -> Reply, parse: fn(&str) -> Option<String>) -> Option<String> {
    let _block = plx_base::task::assert_may_block(const { &plx_base::task::BlockingLabel::new("LS2 sound output") });
    let started = std::time::Instant::now();
    match hook() {
        Reply::NoPlatform => None,
        Reply::Unavailable => {
            plx_base::eventlog::log(&format!("sound: output unavailable after {}ms", started.elapsed().as_millis()));
            None
        }
        Reply::Reply(raw) => {
            let name = parse(&raw);
            plx_base::eventlog::log(&format!(
                "sound: output {} read in {}ms",
                name.as_deref().unwrap_or("unreadable"),
                started.elapsed().as_millis()
            ));
            name
        }
    }
}

pub fn arc_output(output: &str) -> bool {
    output == "external_arc" || output.starts_with("external_arc_")
}

pub fn receiver_output(output: &str) -> bool {
    arc_output(output) || output == "external_optical"
}

pub fn hbr_supported() -> bool {
    cfg!(all(target_os = "linux", target_arch = "arm"))
        && super::device::info().major == 6
        && crate::devcaps::audio_stack() == crate::devcaps::AudioStack::Liblxa
}

#[cfg(unix)]
fn validate_hbr_node(meta: &std::fs::Metadata) -> std::io::Result<()> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    let invalid = || std::io::Error::new(std::io::ErrorKind::InvalidData, "not an earc_route device");
    if !meta.file_type().is_char_device() {
        return Err(invalid());
    }
    let dev = meta.rdev() as libc::dev_t;
    let (major, minor) = (libc::major(dev), libc::minor(dev));
    let uevent = std::fs::read_to_string(format!("/sys/dev/char/{major}:{minor}/uevent"))?;
    uevent.lines().any(|line| line == "DEVNAME=earc_route").then_some(()).ok_or_else(invalid)
}

pub fn hbr_available() -> bool {
    #[cfg(unix)]
    if hbr_supported() {
        return std::fs::symlink_metadata("/dev/earc_route")
            .and_then(|meta| validate_hbr_node(&meta)).is_ok();
    }
    false
}

pub fn hbr_lease() -> std::io::Result<std::fs::File> {
    #[cfg(unix)]
    if hbr_available() {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut node = std::fs::OpenOptions::new().write(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open("/dev/earc_route")?;
        validate_hbr_node(&node.metadata()?)?;
        node.write_all(b"2")?;
        return Ok(node);
    }
    Err(std::io::ErrorKind::Unsupported.into())
}

pub fn parse_output(raw: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(raw).ok()?;
    if v["returnValue"].as_bool() != Some(true) {
        return None;
    }
    checked_name(v["settings"]["soundOutput"].as_str()?)
}

fn parse_active_output(raw: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(raw).ok()?;
    if v["returnValue"].as_bool() != Some(true) {
        return None;
    }
    checked_name(v["soundOutput"].as_str()?)
}

fn checked_name(name: &str) -> Option<String> {
    let spelled_like_one = (1..=32).contains(&name.len())
        && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
    spelled_like_one.then(|| name.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn receiver_profile_adds_only_the_opted_in_original_formats() {
        let base = crate::devcaps::Caps::assumed();
        assert!(!base.app_decodes_lossy_track("dts", 6, 48_000, false));
        let core = base.clone().with_receiver_audio(false);
        assert!(core.app_decodes_lossy_track("dca", 6, 48_000, false));
        assert!(!core.app_decodes_lossy_track("truehd", 8, 48_000, false));
        let hbr = base.with_receiver_audio(true);
        assert!(hbr.app_decodes_lossy_track("truehd", 8, 48_000, false));
        assert!(!hbr.app_decodes_lossy_track("mp3", 2, 48_000, false));
    }

    #[test]
    fn only_the_active_receiver_reply_permits_passthrough() {
        let actual = r#"{"returnValue":true,"soundOutput":"external_arc_sound_alive","lastSoundOutput":"tv_speaker"}"#;
        let configured = r#"{"returnValue":true,"settings":{"soundOutput":"external_arc"}}"#;
        let refused = r#"{"returnValue":false,"soundOutput":"external_arc"}"#;
        assert!(parse_active_output(actual).is_some_and(|out| arc_output(&out)));
        assert_eq!(parse_active_output(configured), None);
        assert_eq!(parse_active_output(refused), None);
        assert!(receiver_output("external_optical"));
        assert!(!arc_output("external_optical"));
        assert!(!receiver_output("external_arcade"));
        assert!(!receiver_output("bt_soundbar"));
    }

    #[test]
    fn the_verified_replies_name_their_output() {
        let speaker = r#"{"category":"sound","method":"getSystemSettings","settings":{"soundOutput":"tv_speaker"},"returnValue":true}"#;
        let headphones = r#"{"category":"sound","method":"getSystemSettings","settings":{"soundOutput":"bt_soundbar"},"returnValue":true}"#;
        assert_eq!(parse_output(speaker).as_deref(), Some("tv_speaker"));
        assert_eq!(parse_output(headphones).as_deref(), Some("bt_soundbar"));
    }

    #[test]
    fn a_reply_that_is_not_an_answer_names_nothing() {
        for (why, raw) in [
            ("no key", r#"{"category":"sound","settings":{},"returnValue":true}"#),
            ("no settings", r#"{"returnValue":true}"#),
            ("refused", r#"{"returnValue":false,"errorText":"denied"}"#),
            ("refused with a value", r#"{"settings":{"soundOutput":"tv_speaker"},"returnValue":false}"#),
            ("no returnValue", r#"{"settings":{"soundOutput":"tv_speaker"}}"#),
            ("not a string", r#"{"settings":{"soundOutput":3},"returnValue":true}"#),
            ("empty", r#"{"settings":{"soundOutput":""},"returnValue":true}"#),
            ("garbage", "not json at all"),
            ("empty body", ""),
            ("an array", "[1,2]"),
        ] {
            assert_eq!(parse_output(raw), None, "{why}");
        }
    }

    #[test]
    fn a_name_that_could_not_be_an_output_is_refused() {
        let wrap = |name: &str| format!(r#"{{"settings":{{"soundOutput":"{name}"}},"returnValue":true}}"#);
        assert_eq!(parse_output(&wrap("external_arc")).as_deref(), Some("external_arc"));
        assert_eq!(parse_output(&wrap("tv speaker")), None, "a space");
        assert_eq!(parse_output(&wrap("TV_Speaker")), None, "upper case is not how the firmware spells one");
        assert_eq!(parse_output(&wrap(&"a".repeat(33))), None, "longer than any output name");
        assert_eq!(parse_output(&wrap(&"a".repeat(32))).as_deref(), Some(&*"a".repeat(32)));
    }

    #[test]
    fn off_device_no_bus_is_touched() {
        assert_eq!(output(), None);
    }
}
