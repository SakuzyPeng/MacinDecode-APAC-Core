//! Optional explanations for observed native failures, never input eligibility.
use crate::error::Error;
use apac_core::config::{Recording, parse_recorded};
use sha2::{Digest, Sha256};
use std::{fs::File, io};

const COMPONENT: &str =
    "/System/Library/Components/AudioCodecs.component/Contents/MacOS/AudioCodecs";
const INVALID_DATA: i32 = i32::from_be_bytes(*b"!dat");
const ARM64E: [u32; 2] = [0x0100_000c, 0x8000_0002];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Component {
    system: &'static str,
    uuid: [u8; 16],
    sha256: &'static str,
}

const MACOS_27_2: Component = Component {
    system: "macOS 27.2 (26B123)",
    uuid: 0x61c4_4b37_3b5d_3376_90ac_8e17_06ff_3b20_u128.to_be_bytes(),
    sha256: "5bd433b1cd97b1a93d1b5c389c1b46314757045a51c9e51d3cbf5212cab294b2",
};
const MACOS_27_3: Component = Component {
    system: "macOS 27.3 (26C62)",
    uuid: 0x64d4_eba1_6dd5_3f3a_a6e2_3dc8_edc3_7cb0_u128.to_be_bytes(),
    sha256: "084d05973eeb30fea4d5cdb44b912ccbafa28b7ce4a7bb9ca04fab6882a537e0",
};

unsafe extern "C" {
    fn apac_loaded_codec_identity(uuid: *mut u8, cpu: *mut u32) -> i32;
}

fn identify(
    uuid: [u8; 16],
    cpu: [u32; 2],
    file_digest: impl FnOnce() -> Option<String>,
) -> Option<Component> {
    if cpu != ARM64E {
        return None;
    }
    // The loaded slice and the on-disk file must identify the same build.
    let component = [MACOS_27_2, MACOS_27_3]
        .into_iter()
        .find(|c| c.uuid == uuid)?;
    (file_digest()? == component.sha256).then_some(component)
}

fn qualified_component() -> Option<Component> {
    let mut uuid = [0; 16];
    let mut cpu = [0; 2];
    // Both buffers have the exact lengths required by the bridge.
    if unsafe { apac_loaded_codec_identity(uuid.as_mut_ptr(), cpu.as_mut_ptr()) } != 1 {
        return None;
    }
    identify(uuid, cpu, || {
        let mut digest = Sha256::new();
        io::copy(&mut File::open(COMPONENT).ok()?, &mut digest).ok()?;
        Some(format!("{:x}", digest.finalize()))
    })
}

enum DecodeStage {
    CookieOrClientFormat,
    Other,
}

fn decode_stage(operation: &str) -> Option<DecodeStage> {
    match operation.split_once(" (")?.0 {
        "AudioConverterSetProperty(DecompressionMagicCookie)"
        | "AudioConverterSetProperty(DecompressionMagicCookie/replay)"
        | "ExtAudioFileSetProperty(ClientDataFormat)" => Some(DecodeStage::CookieOrClientFormat),
        "ExtAudioFileWrapAudioFileID(read)"
        | "ExtAudioFileSetProperty(ClientChannelLayout)"
        | "ExtAudioFileGetProperty(FileLengthFrames)"
        | "ExtAudioFileSeek"
        | "ExtAudioFileRead" => Some(DecodeStage::Other),
        _ => None,
    }
}

fn dynamic_coefficients(recording: &Recording) -> Option<u64> {
    recording.fields.iter().find_map(|field| {
        let prefix = field
            .name
            .strip_suffix(".hoa.dynamic_selection_config_present")?;
        if !prefix.starts_with("components[") || field.value.as_bool() != Some(true) {
            return None;
        }
        let count = recording
            .derived
            .get(&format!("{prefix}.hoa.coefficient_count"))?
            .as_u64()?;
        (count > 36).then_some(count)
    })
}

fn radiation_precision(recording: &Recording) -> Option<u8> {
    // Group parameter 11, type 3 declares precision before the pattern, even
    // for patterns that carry no numeric values. Global parameter 11 differs.
    recording
        .fields
        .array_windows()
        .find_map(|[id, kind, precision]| {
            let parameter = precision.name.strip_suffix(".precision")?;
            if !parameter.starts_with("ancillary.metadata.groups[")
                || !parameter.contains("].data.parameters[")
                || id.name.strip_suffix(".id") != Some(parameter)
                || id.value.as_u64() != Some(11)
                || kind.name.strip_suffix(".type") != Some(parameter)
                || kind.value.as_u64() != Some(3)
            {
                return None;
            }
            match precision.value.as_u64()? {
                2 => Some(32),
                3 => Some(64),
                _ => None,
            }
        })
}

fn explain(
    mut error: Error,
    cookie: &[u8],
    qualified: impl FnOnce() -> Option<Component>,
) -> Error {
    if error.os_status != Some(INVALID_DATA) {
        return error;
    }
    let Some(stage) = decode_stage(&error.operation) else {
        return error;
    };
    let Ok((config, recording)) = parse_recorded(cookie) else {
        return error;
    };
    if !config.is_complete() {
        return error;
    }
    let coefficients = dynamic_coefficients(&recording);
    let precision = match stage {
        DecodeStage::CookieOrClientFormat => radiation_precision(&recording),
        DecodeStage::Other => None,
    };
    if coefficients.is_none() && precision.is_none() {
        return error;
    }
    let Some(component) = qualified() else {
        return error;
    };
    if let Some(count) = coefficients {
        error.message.push_str(&format!(
            "; this configuration uses HOA dynamic selection with {count} internal coefficients, \
             which exceeds the limit of 36 in the verified {} AudioCodecs component",
            component.system
        ));
    }
    if component == MACOS_27_3
        && let Some(bits) = precision
    {
        error.message.push_str(&format!(
            ". The renderer metadata declares {bits}-bit radiation pattern precision \
             (group parameter 11, type 3). The verified {} AudioCodecs component \
             accepts only 8 or 16 bits for this field",
            component.system
        ));
    }
    error
}

pub(crate) fn explain_decode_error(error: Error, cookie: &[u8]) -> Error {
    explain(error, cookie, qualified_component)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    const HOA: &str = include_str!("../tests/data/hoa-native-boundary.json");
    const RENDERER: &str = include_str!("../tests/data/renderer-native-boundary.json");
    const SETUP: [&str; 3] = [
        "AudioConverterSetProperty(DecompressionMagicCookie) (create packet decoder)",
        "AudioConverterSetProperty(DecompressionMagicCookie/replay) (set cookie after processing policy)",
        "ExtAudioFileSetProperty(ClientDataFormat) (prepare reference decode)",
    ];

    fn fixtures(json: &str) -> Vec<Value> {
        let mut data: Value = serde_json::from_str(json).unwrap();
        serde_json::from_value(data["cases"].take()).unwrap()
    }

    fn cookie(case: &Value) -> Vec<u8> {
        case["cookie_hex"]
            .as_str()
            .unwrap()
            .as_bytes()
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
            .collect()
    }

    fn native_error() -> Error {
        Error::native(SETUP[0], INVALID_DATA)
    }

    fn assert_only_message_changed(original: &Error, result: &Error) {
        assert!(result.message.starts_with(&original.message));
        let mut value = serde_json::to_value(result).unwrap();
        value["message"] = serde_json::json!(original.message);
        assert_eq!(value, serde_json::to_value(original).unwrap());
    }

    #[test]
    fn explanation_requires_dynamic_selection_above_36_and_preserves_status() {
        for case in fixtures(HOA) {
            let original = native_error();
            let expected = case["dynamic_selection"] == true
                && case["internal_coefficients"].as_u64().unwrap() > 36;
            for component in [MACOS_27_2, MACOS_27_3] {
                let error = explain(original.clone(), &cookie(&case), || {
                    assert!(expected, "identity should only be read for matching input");
                    Some(component)
                });
                assert_eq!(error.message.contains("limit of 36"), expected);
                assert_eq!(error.message.contains(component.system), expected);
                assert_only_message_changed(&original, &error);
            }
        }
    }

    #[test]
    fn radiation_requires_complete_group_precision_and_verified_27_3_setup() {
        for case in fixtures(RENDERER) {
            let raw = cookie(&case);
            let (config, _) = parse_recorded(&raw).unwrap();
            assert_eq!(config.is_complete(), case["complete"], "{}", case["name"]);
            let bits = case["expected_bits"].as_u64();
            for operation in SETUP {
                let original = Error::native(operation, INVALID_DATA);
                for component in [None, Some(MACOS_27_2), Some(MACOS_27_3)] {
                    let error = explain(original.clone(), &raw, || {
                        assert!(
                            bits.is_some(),
                            "unexpected identity read for {}",
                            case["name"]
                        );
                        component
                    });
                    if let (Some(width), Some(MACOS_27_3)) = (bits, component) {
                        assert!(error.message.contains(&format!("{width}-bit radiation")));
                        assert!(error.message.contains("8 or 16 bits"));
                        assert!(error.message.contains("macOS 27.3 (26C62)"));
                        assert!(!error.message.contains("HOA dynamic"));
                    } else {
                        assert_eq!(error.message, original.message, "{}", case["name"]);
                    }
                    assert_only_message_changed(&original, &error);
                }
            }
            let read = Error::native("ExtAudioFileRead (reference decode)", INVALID_DATA);
            let error = explain(read.clone(), &raw, || panic!("late identity read"));
            assert_eq!(error.message, read.message);
        }
    }

    #[test]
    fn unqualified_component_bad_cookie_and_unrelated_errors_remain_original() {
        let raw = cookie(&fixtures(HOA)[1]);
        let expected = serde_json::to_value(native_error()).unwrap();
        assert_eq!(
            serde_json::to_value(explain(native_error(), &raw, || None)).unwrap(),
            expected
        );
        for bad in [&[][..], &raw[..raw.len() - 1]] {
            assert_eq!(
                serde_json::to_value(explain(native_error(), bad, || panic!("identity read")))
                    .unwrap(),
                expected
            );
        }
        for original in [
            Error::native("AudioConverterFillComplexBuffer (replay)", INVALID_DATA),
            Error::native(
                "ExtAudioFileSetProperty(ClientDataFormat/encode) (encode)",
                INVALID_DATA,
            ),
            Error::native(
                "AudioConverterSetProperty(DecompressionMagicCookie) (create packet decoder)",
                -50,
            ),
        ] {
            let expected = serde_json::to_value(&original).unwrap();
            assert_eq!(
                serde_json::to_value(explain(original, &raw, || panic!("identity read"))).unwrap(),
                expected
            );
        }
    }

    #[test]
    fn both_replay_policies_and_file_initialization_can_explain_the_same_limit() {
        let raw = cookie(&fixtures(HOA)[1]);
        for operation in SETUP
            .into_iter()
            .chain(["ExtAudioFileRead (reference decode)"])
        {
            let result = explain(Error::native(operation, INVALID_DATA), &raw, || {
                Some(MACOS_27_3)
            });
            assert!(result.message.contains("37 internal coefficients"));
        }
    }

    #[test]
    fn architecture_uuid_and_digest_must_identify_one_build() {
        let unexpected = || panic!("should not hash the component");
        assert_eq!(identify([0; 16], ARM64E, unexpected), None);
        for slice in [MACOS_27_2, MACOS_27_3] {
            assert_eq!(identify(slice.uuid, [0x0100_0007, 3], unexpected), None);
            assert_eq!(
                identify(slice.uuid, [0x0100_000c, 0x8000_000c], unexpected),
                None
            );
            assert_eq!(identify(slice.uuid, ARM64E, || None), None);
            for file in [MACOS_27_2, MACOS_27_3] {
                let result = identify(slice.uuid, ARM64E, || Some(file.sha256.to_owned()));
                assert_eq!(result, (slice == file).then_some(slice));
            }
        }
    }
}
