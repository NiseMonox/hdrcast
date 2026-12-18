//! sender.json and receiver.json stay the files the C# apps wrote (DataContractJsonSerializer): camelCase
//! names, enums as numbers, a missing field = its default, unknown fields ignored. Loading never fails.

use std::path::PathBuf;

use hdrcast_media::receiver::{DisplayMode, HwDecMode, ReceiverFrontend, ReceiverSettings};
use hdrcast_media::sender::{
    AudioCodec, HdrMode, QualityPreset, ScaleMode, SenderSettings, VideoEncoder,
};
use hdrcast_media::Platform;
use serde_json::{json, Value};

/// A directory of its own under the system temp directory, removed when dropped.
struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> TempDir {
        let dir = std::env::temp_dir().join(format!("hdrcast-media-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        TempDir(dir)
    }

    fn file(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn keys(value: &Value) -> Vec<&str> {
    value
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect()
}

/// A sender.json laid out as 0.2.4 wrote it, with a user's choices in it. The layout was compared with the
/// file 0.2.4 left on the development PC: two-space indent, members in [DataMember(Order)] order, whole
/// doubles without a fraction, CRLF line ends, no byte order mark.
const SENDER_0_2_4: &str = r#"{
  "outputIndex": 1,
  "outputDeviceName": "\\\\.\\DISPLAY2",
  "outputFriendlyName": "AW3225QF",
  "fps": 120,
  "scale": 1,
  "hdrMode": 1,
  "cursor": false,
  "sdrWhite": 200,
  "encoder": 5,
  "quality": 2,
  "bitrateMbps": 80,
  "gopSeconds": 1.5,
  "bufferSeconds": 2,
  "bFrames": false,
  "lookahead": true,
  "audio": true,
  "audioDevice": "{0.0.0.00000000}.{6f1b7a3c-0000-4000-8000-000000000001}",
  "audioCodec": 2,
  "audioBitrateKbps": 128,
  "audioExcludeApp": "Discord.exe",
  "maxViewers": 6,
  "uploadMbps": 1000,
  "ffmpegPath": "D:\\HdrCast-0.2.4\\tools\\ffmpeg.exe"
}"#;

const RECEIVER_0_2_4: &str = r#"{
  "latencyMs": 3500,
  "expectedBitrateMbps": 80,
  "displayMode": 2,
  "toneMapping": "spline",
  "hwDec": 2,
  "bufferSeconds": 2.5,
  "fullscreen": true,
  "fullscreenScreen": 1,
  "frontend": 1,
  "mpvPath": "D:\\HdrCast-0.2.4\\tools\\mpv.exe",
  "ffmpegPath": "",
  "autoCatchUp": false,
  "targetPeakNits": 400,
  "lastHost": "q83vEjRWeJA_dzSLwjkZeg"
}"#;

#[test]
fn a_sender_file_written_by_0_2_4_is_read_whole() {
    let dir = TempDir::new("sender-024");
    let path = dir.file(SenderSettings::FILE_NAME);
    std::fs::write(&path, SENDER_0_2_4.replace('\n', "\r\n")).unwrap();
    let s = SenderSettings::load(&path);
    // loading normalises for this machine; LibX265 exists everywhere, so nothing is repaired here
    let expected = SenderSettings {
        output_index: 1,
        output_device_name: r"\\.\DISPLAY2".to_string(),
        output_friendly_name: "AW3225QF".to_string(),
        fps: 120,
        scale: ScaleMode::H1440,
        hdr_mode: HdrMode::ForceSdr,
        cursor: false,
        sdr_white: 200.0,
        encoder: VideoEncoder::LibX265,
        quality: QualityPreset::Quality,
        bitrate_mbps: 80,
        gop_seconds: 1.5,
        // 2 s was the default buffer, which no page ever offered: it becomes today's (0.3.2)
        buffer_seconds: SenderSettings::DEFAULT_BUFFER_SECONDS,
        b_frames: false,
        lookahead: true,
        keyframe_on_request: false,
        audio: true,
        audio_device: "{0.0.0.00000000}.{6f1b7a3c-0000-4000-8000-000000000001}".to_string(),
        audio_codec: AudioCodec::Opus,
        audio_bitrate_kbps: 128,
        audio_exclude_app: "Discord.exe".to_string(),
        max_viewers: 6,
        upload_mbps: 1000,
        // a file without it ends broadcasts that everyone left, as fresh settings do
        end_when_viewers_leave: true,
        // and lets viewers ask for a lower bitrate
        bitrate_requests: true,
        // and has no port forwarded by hand
        fixed_port: 0,
        // and offers control mode, at its own defaults
        control_mode: true,
        control_bitrate_mbps: SenderSettings::DEFAULT_CONTROL_BITRATE_MBPS,
        control_fps: 60,
        // and makes no virtual display for a viewer in control until this computer's user allows it
        virtual_display: false,
        ffmpeg_path: r"D:\HdrCast-0.2.4\tools\ffmpeg.exe".to_string(),
        settings_version: SenderSettings::SETTINGS_VERSION,
    };
    assert_eq!(s, expected);
}

#[test]
fn the_old_default_keyframe_interval_and_buffer_become_todays_once() {
    let dir = TempDir::new("sender-0-3-1");
    let path = dir.file(SenderSettings::FILE_NAME);
    let load = |text: &str| {
        std::fs::write(&path, text).unwrap();
        SenderSettings::load(&path)
    };
    // what 0.3.1 wrote with its defaults
    let s = load(r#"{"bitrateMbps":40,"gopSeconds":2.0,"bufferSeconds":2.0}"#);
    assert_eq!((s.gop_seconds, s.buffer_seconds, s.settings_version), (1.0, 0.25, SenderSettings::SETTINGS_VERSION));
    // other values were chosen: they stay
    let s = load(r#"{"gopSeconds":3.0,"bufferSeconds":1.0}"#);
    assert_eq!((s.gop_seconds, s.buffer_seconds), (3.0, 1.0));
    // written since: 2 s is a choice now
    let s = load(r#"{"gopSeconds":2.0,"bufferSeconds":2.0,"settingsVersion":1}"#);
    assert_eq!((s.gop_seconds, s.buffer_seconds), (2.0, 2.0));
    // saved and read back: the number goes into the file
    s.save(&path).unwrap();
    assert!(std::fs::read_to_string(&path).unwrap().contains("\"settingsVersion\": 1"));
    assert_eq!(SenderSettings::load(&path), s);
    // fresh settings have today's values; a file without the two has them too
    let fresh = SenderSettings::default();
    assert_eq!((fresh.gop_seconds, fresh.buffer_seconds, fresh.settings_version), (1.0, 0.25, 1));
    assert_eq!(load("{}").gop_seconds, 1.0);
    // the buffer may go down to a quarter of a second now (0.5 s before)
    assert_eq!(load(r#"{"bufferSeconds":0.1,"settingsVersion":1}"#).buffer_seconds, 0.25);
}

#[test]
fn a_fixed_port_is_1024_to_65535_and_anything_else_means_none() {
    let dir = TempDir::new("sender-fixed-port");
    let path = dir.file(SenderSettings::FILE_NAME);
    let load = |text: &str| {
        std::fs::write(&path, text).unwrap();
        SenderSettings::load(&path).fixed_port
    };
    assert_eq!(SenderSettings::default().fixed_port, 0);
    for port in [1024, 18652, 65535] {
        assert_eq!(load(&format!(r#"{{"fixedPort":{port}}}"#)), port);
    }
    for wrong in [0, 80, 1023, -1, 65536, 100_000] {
        assert_eq!(load(&format!(r#"{{"fixedPort":{wrong}}}"#)), 0, "{wrong}");
    }
}

#[test]
fn a_receiver_file_written_by_0_2_4_is_read_whole() {
    let dir = TempDir::new("receiver-024");
    let path = dir.file(ReceiverSettings::FILE_NAME);
    // Notepad's byte order mark must not matter
    std::fs::write(&path, format!("\u{feff}{RECEIVER_0_2_4}")).unwrap();
    let expected = ReceiverSettings {
        latency_ms: 3500,
        expected_bitrate_mbps: 80,
        display_mode: DisplayMode::SdrToneMap,
        tone_mapping: "spline".to_string(),
        hw_dec: HwDecMode::D3d11vaCopy,
        buffer_seconds: 2.5,
        fullscreen: true,
        fullscreen_screen: 1,
        frontend: ReceiverFrontend::FfmpegPipe,
        mpv_path: r"D:\HdrCast-0.2.4\tools\mpv.exe".to_string(),
        ffmpeg_path: String::new(),
        auto_catch_up: false,
        target_peak_nits: 400,
        last_host: "q83vEjRWeJA_dzSLwjkZeg".to_string(),
        // a file from before 0.3.7 watches, as it always did
        control_mode: false,
        // and one from before 0.3.10 asks for the resend headroom by the delay, and no host for a lower bitrate
        overhead_percent: 0,
        bitrate_limits: Default::default(),
        // and, in control mode, has a host that can make one share a virtual display like its screen
        virtual_display: true,
    };
    assert_eq!(ReceiverSettings::load(&path), expected);
}

#[test]
fn the_field_names_and_their_order_are_the_data_member_names() {
    let sender = serde_json::to_value(SenderSettings::defaults_for(Platform::Windows)).unwrap();
    // 0.2.4's members in its order, with 0.3.3's switch next to the other encoder options and the broadcast's
    // end next to the viewer limits, then the number 0.3.2 added
    let csharp = serde_json::from_str::<Value>(SENDER_0_2_4).unwrap();
    let mut expected = keys(&csharp);
    let (keyframes, version) = ("keyframeOnRequest".to_string(), "settingsVersion".to_string());
    let (end, requests) = ("endWhenViewersLeave".to_string(), "bitrateRequests".to_string());
    let fixed_port = "fixedPort".to_string();
    let control = [
        "controlMode".to_string(),
        "controlBitrateMbps".to_string(),
        "controlFps".to_string(),
        "virtualDisplay".to_string(),
    ];
    let after = expected.iter().position(|k| *k == "lookahead").unwrap() + 1;
    expected.insert(after, &keyframes);
    let after = expected.iter().position(|k| *k == "uploadMbps").unwrap() + 1;
    expected.insert(after, &end);
    expected.insert(after + 1, &requests);
    expected.insert(after + 2, &fixed_port);
    for (i, key) in control.iter().enumerate() {
        expected.insert(after + 3 + i, key);
    }
    expected.push(&version);
    assert_eq!(keys(&sender), expected);
    assert_eq!(
        keys(&sender),
        [
            "outputIndex",
            "outputDeviceName",
            "outputFriendlyName",
            "fps",
            "scale",
            "hdrMode",
            "cursor",
            "sdrWhite",
            "encoder",
            "quality",
            "bitrateMbps",
            "gopSeconds",
            "bufferSeconds",
            "bFrames",
            "lookahead",
            "keyframeOnRequest",
            "audio",
            "audioDevice",
            "audioCodec",
            "audioBitrateKbps",
            "audioExcludeApp",
            "maxViewers",
            "uploadMbps",
            "endWhenViewersLeave",
            "bitrateRequests",
            "fixedPort",
            "controlMode",
            "controlBitrateMbps",
            "controlFps",
            "virtualDisplay",
            "ffmpegPath",
            "settingsVersion",
        ]
    );
    let receiver = serde_json::to_value(ReceiverSettings::default()).unwrap();
    // 0.2.4's members in its order, then 0.3.7's choice of control mode, 0.3.10's resend headroom and bitrate
    // limits, and 0.3.16's virtual display
    let csharp_receiver = serde_json::from_str::<Value>(RECEIVER_0_2_4).unwrap();
    let mut expected = keys(&csharp_receiver);
    let (control_mode, overhead) = ("controlMode".to_string(), "overheadPercent".to_string());
    let (limits, virtual_display) = ("bitrateLimits".to_string(), "virtualDisplay".to_string());
    expected.push(&control_mode);
    expected.push(&overhead);
    expected.push(&limits);
    expected.push(&virtual_display);
    assert_eq!(keys(&receiver), expected);
    assert_eq!(
        keys(&receiver),
        [
            "latencyMs",
            "expectedBitrateMbps",
            "displayMode",
            "toneMapping",
            "hwDec",
            "bufferSeconds",
            "fullscreen",
            "fullscreenScreen",
            "frontend",
            "mpvPath",
            "ffmpegPath",
            "autoCatchUp",
            "targetPeakNits",
            "lastHost",
            "controlMode",
            "overheadPercent",
            "bitrateLimits",
            "virtualDisplay",
        ]
    );
}

#[test]
fn enums_are_written_as_their_numbers() {
    let sender = serde_json::to_value(SenderSettings {
        scale: ScaleMode::H720,
        hdr_mode: HdrMode::ForceSdr,
        encoder: VideoEncoder::HevcVideoToolbox,
        quality: QualityPreset::Quality,
        audio_codec: AudioCodec::Opus,
        ..SenderSettings::default()
    })
    .unwrap();
    assert_eq!(
        (&sender["scale"], &sender["hdrMode"], &sender["encoder"]),
        (&json!(3), &json!(1), &json!(6))
    );
    assert_eq!(
        (&sender["quality"], &sender["audioCodec"]),
        (&json!(2), &json!(2))
    );
    // the defaults of a Windows sender, as 0.2.4 would have written them but for 0.3.2's keyframe interval and
    // buffer, and the number that says so
    let defaults = serde_json::to_value(SenderSettings::defaults_for(Platform::Windows)).unwrap();
    assert_eq!(
        defaults,
        json!({
            "outputIndex": 0, "outputDeviceName": "", "outputFriendlyName": "", "fps": 60, "scale": 0, "hdrMode": 0,
            "cursor": true, "sdrWhite": 80.0, "encoder": 0, "quality": 1, "bitrateMbps": 40, "gopSeconds": 1.0,
            "bufferSeconds": 0.25, "bFrames": true, "lookahead": true, "keyframeOnRequest": false, "audio": true, "audioDevice": "default",
            "audioCodec": 1, "audioBitrateKbps": 192, "audioExcludeApp": "", "maxViewers": 4, "uploadMbps": 0,
            "endWhenViewersLeave": true, "bitrateRequests": true, "fixedPort": 0, "controlMode": true, "controlBitrateMbps": 30, "controlFps": 60, "virtualDisplay": false, "ffmpegPath": "",
            "settingsVersion": 1
        })
    );

    let receiver = serde_json::to_value(ReceiverSettings {
        display_mode: DisplayMode::HdrPassthrough,
        hw_dec: HwDecMode::No,
        frontend: ReceiverFrontend::FfmpegPipe,
        ..ReceiverSettings::default()
    })
    .unwrap();
    assert_eq!(
        (
            &receiver["displayMode"],
            &receiver["hwDec"],
            &receiver["frontend"]
        ),
        (&json!(1), &json!(3), &json!(1))
    );
    assert_eq!(
        serde_json::to_value(ReceiverSettings::default()).unwrap(),
        json!({
            "latencyMs": 1500, "expectedBitrateMbps": 100, "displayMode": 0, "toneMapping": "bt.2390", "hwDec": 1,
            "bufferSeconds": 1.5, "fullscreen": false, "fullscreenScreen": 0, "frontend": 0, "mpvPath": "",
            "ffmpegPath": "", "autoCatchUp": true, "targetPeakNits": 0, "lastHost": "", "controlMode": false,
            "overheadPercent": 0, "bitrateLimits": {}, "virtualDisplay": true
        })
    );
}

#[test]
fn missing_fields_are_defaults_and_unknown_ones_are_ignored() {
    let s: SenderSettings =
        serde_json::from_str(r#"{"bitrateMbps":25,"somethingNew":{"a":[1,2]},"mode":1}"#).unwrap();
    assert_eq!(
        s,
        SenderSettings {
            bitrate_mbps: 25,
            settings_version: 0, // no number: a file from before 0.3.2
            ..SenderSettings::default()
        }
    );
    assert_eq!(
        serde_json::from_str::<SenderSettings>("{}").unwrap(),
        SenderSettings { settings_version: 0, ..SenderSettings::default() }
    );

    let r: ReceiverSettings =
        serde_json::from_str(r#"{"hwDec":3,"host":"relay","password":"pw"}"#).unwrap();
    assert_eq!(
        r,
        ReceiverSettings {
            hw_dec: HwDecMode::No,
            ..ReceiverSettings::default()
        }
    );
    assert_eq!(
        serde_json::from_str::<ReceiverSettings>("{}").unwrap(),
        ReceiverSettings::default()
    );
}

#[test]
fn numbers_that_name_no_enum_value_do_not_cost_the_other_settings() {
    let s: SenderSettings = serde_json::from_str(
        r#"{"scale":9,"hdrMode":-1,"quality":7,"audioCodec":5,"encoder":3,"fps":30}"#,
    )
    .unwrap();
    assert_eq!(
        (s.scale, s.hdr_mode, s.quality, s.audio_codec),
        (
            ScaleMode::Native,
            HdrMode::Auto,
            QualityPreset::Balanced,
            AudioCodec::Aac
        )
    );
    assert_eq!(s.fps, 30);
    assert_eq!(s.normalized().encoder, SenderSettings::default().encoder);

    let r: ReceiverSettings =
        serde_json::from_str(r#"{"displayMode":9,"hwDec":42,"frontend":7,"latencyMs":2000}"#)
            .unwrap();
    assert_eq!(
        (r.display_mode, r.hw_dec, r.frontend),
        (
            DisplayMode::Auto,
            HwDecMode::D3d11va,
            ReceiverFrontend::Auto
        )
    );
    assert_eq!(r.latency_ms, 2000);
}

#[test]
fn null_strings_are_repaired_like_the_csharp_normalize_did() {
    let s: SenderSettings = serde_json::from_str(
        r#"{"outputDeviceName":null,"outputFriendlyName":null,"audioDevice":null,"audioExcludeApp":null,"ffmpegPath":null,"fps":30}"#,
    )
    .unwrap();
    let s = s.normalized();
    assert_eq!(
        (
            s.audio_device.as_str(),
            s.audio_exclude_app.as_str(),
            s.ffmpeg_path.as_str(),
            s.fps
        ),
        ("default", "", "", 30)
    );

    let r: ReceiverSettings = serde_json::from_str(
        r#"{"toneMapping":null,"mpvPath":null,"ffmpegPath":null,"lastHost":null,"latencyMs":2000}"#,
    )
    .unwrap();
    let r = r.normalized();
    assert_eq!(
        (
            r.tone_mapping.as_str(),
            r.mpv_path.as_str(),
            r.last_host.as_str(),
            r.latency_ms
        ),
        ("bt.2390", "", "", 2000)
    );
}

#[test]
fn loading_never_fails() {
    let dir = TempDir::new("corrupt");
    let sender = dir.file("sender.json");
    let receiver = dir.file("receiver.json");
    // missing
    assert_eq!(SenderSettings::load(&sender), SenderSettings::default());
    assert_eq!(
        ReceiverSettings::load(&receiver),
        ReceiverSettings::default()
    );
    // corrupt, empty, the wrong shape, a field of the wrong type: the defaults, like the C# apps
    for text in [
        "{\"fps\": 30,",
        "",
        "null",
        "[1,2,3]",
        "\"sender\"",
        r#"{"fps":"sixty"}"#,
        r#"{"latencyMs":"x","fps":[]}"#,
        "\u{0}\u{1}garbage",
    ] {
        std::fs::write(&sender, text).unwrap();
        std::fs::write(&receiver, text).unwrap();
        assert_eq!(
            SenderSettings::load(&sender),
            SenderSettings::default(),
            "{text:?}"
        );
        assert_eq!(
            ReceiverSettings::load(&receiver),
            ReceiverSettings::default(),
            "{text:?}"
        );
    }
    // a directory where the file should be
    std::fs::remove_file(&sender).unwrap();
    std::fs::create_dir(&sender).unwrap();
    assert_eq!(SenderSettings::load(&sender), SenderSettings::default());
}

#[test]
fn loading_normalises_what_it_read() {
    let dir = TempDir::new("normalise");
    let sender = dir.file("sender.json");
    std::fs::write(&sender, r#"{"fps":0,"bitrateMbps":9999,"maxViewers":99,"audioExcludeApp":"  discord ","encoder":1}"#).unwrap();
    let s = SenderSettings::load(&sender);
    assert_eq!(
        (
            s.fps,
            s.bitrate_mbps,
            s.max_viewers,
            s.audio_exclude_app.as_str()
        ),
        (60, 500, 16, "discord.exe")
    );
    assert_eq!(s.encoder, SenderSettings::default().encoder);

    let receiver = dir.file("receiver.json");
    std::fs::write(
        &receiver,
        r#"{"latencyMs":5,"targetPeakNits":7,"bufferSeconds":0,"lastHost":" abc "}"#,
    )
    .unwrap();
    let r = ReceiverSettings::load(&receiver);
    assert_eq!(
        (
            r.latency_ms,
            r.target_peak_nits,
            r.buffer_seconds,
            r.last_host.as_str()
        ),
        (1500, 0, 1.5, "abc")
    );
}

#[test]
fn saving_is_atomic_and_round_trips() {
    let dir = TempDir::new("save");
    let sender_path = dir.file("nested").join("sender.json"); // the folder is created
    let sender = SenderSettings {
        output_friendly_name: "显示器 ディスプレイ".to_string(),
        encoder: VideoEncoder::LibX265,
        sdr_white: 203.5,
        bitrate_mbps: 60,
        audio_exclude_app: "Discord.exe".to_string(),
        ..SenderSettings::default()
    };
    sender.save(&sender_path).unwrap();
    sender.save(&sender_path).unwrap(); // replacing an existing file works too
    assert_eq!(SenderSettings::load(&sender_path), sender);
    let text = std::fs::read_to_string(&sender_path).unwrap();
    assert!(
        text.contains("\n  \"encoder\": 5,"),
        "indented, enums as numbers: {text}"
    );
    assert!(
        text.contains("显示器 ディスプレイ"),
        "non-ASCII written as is: {text}"
    );

    let receiver_path = dir.file("receiver.json");
    let receiver = ReceiverSettings {
        latency_ms: 300,
        display_mode: DisplayMode::HdrPassthrough,
        hw_dec: HwDecMode::AutoSafe,
        target_peak_nits: 1000,
        last_host: "q83vEjRWeJA_dzSLwjkZeg".to_string(),
        ..ReceiverSettings::default()
    };
    receiver.save(&receiver_path).unwrap();
    assert_eq!(ReceiverSettings::load(&receiver_path), receiver);

    // no temp file is left behind
    let left: Vec<String> = std::fs::read_dir(&dir.0)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert!(left.iter().all(|name| !name.ends_with(".tmp")), "{left:?}");
    assert!(SenderSettings::default_path()
        .ends_with(std::path::Path::new("HdrCast").join("sender.json")));
    assert_eq!(
        ReceiverSettings::default_path().file_name().unwrap(),
        "receiver.json"
    );
}

#[test]
fn the_ui_can_send_the_structs_back_as_json() {
    // what a web view would post: every field, numbers for enums, whole floats as integers
    let posted = json!({
        "latencyMs": 2000, "expectedBitrateMbps": 60, "displayMode": 1, "toneMapping": "hable", "hwDec": 0,
        "bufferSeconds": 2, "fullscreen": true, "fullscreenScreen": 0, "frontend": 0, "mpvPath": "", "ffmpegPath": "",
        "autoCatchUp": true, "targetPeakNits": 0, "lastHost": ""
    });
    let r: ReceiverSettings = serde_json::from_value(posted).unwrap();
    assert_eq!(
        (r.latency_ms, r.display_mode, r.hw_dec, r.buffer_seconds),
        (2000, DisplayMode::HdrPassthrough, HwDecMode::AutoSafe, 2.0)
    );
    let back: ReceiverSettings = serde_json::from_value(serde_json::to_value(&r).unwrap()).unwrap();
    assert_eq!(back, r);

    let s = SenderSettings {
        encoder: VideoEncoder::HevcQsv,
        scale: ScaleMode::H1080,
        ..SenderSettings::default()
    };
    let back: SenderSettings = serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
    assert_eq!(back, s);
}
