use std::collections::BTreeMap;

use anyhow::{Context, Result};
use gstreamer as gst;
use gstreamer::glib;
use gstreamer::prelude::*;
use qs_proto::VideoCodec;

use crate::config::RateControlMode;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum EncoderBackendKind {
    VaApi,
    Nvenc,
    Vulkan,
    Software,
}

impl EncoderBackendKind {
    pub const fn label(self) -> &'static str {
        match self {
            Self::VaApi => "VA-API",
            Self::Nvenc => "NVENC",
            Self::Vulkan => "Vulkan",
            Self::Software => "CPU",
        }
    }

    pub const fn is_hardware(self) -> bool {
        !matches!(self, Self::Software)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BitrateUnit {
    Kbps,
    Bps,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BitrateSpec {
    pub property: &'static str,
    pub unit: BitrateUnit,
    pub signed: bool,
    pub min: u32,
    pub max: u32,
    pub live: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpeedPresetKind {
    Numeric,
    /// `(enum_value, nick)` pairs preserving non-zero-based enums such as `GstX265SpeedPreset`.
    Enum(Vec<(i32, String)>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpeedPresetSpec {
    pub property: &'static str,
    pub kind: SpeedPresetKind,
    pub min: u32,
    pub max: u32,
    pub default_value: u32,
    pub live: bool,
    pub lower_is_better_quality: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QpProps {
    Single(&'static str),
    PerFrame {
        i: &'static str,
        p: &'static str,
        b: Option<&'static str>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QpSpec {
    pub props: QpProps,
    pub min: u32,
    pub max: u32,
    pub default_value: u32,
    pub live: bool,
}

/// Verified per-encoder rate-control strategy built from actual GObject introspection.
/// Prevents calling `set_property_from_str` with an unverified or nonexistent enum nick.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RateControlStrategy {
    EnumProp {
        prop: &'static str,
        modes: Vec<(RateControlMode, String)>,
    },
    SvtAv1,
    X264Pass {
        modes: Vec<(RateControlMode, String)>,
    },
    Fixed,
}

impl RateControlStrategy {
    pub fn supported_modes(&self) -> Vec<RateControlMode> {
        match self {
            Self::EnumProp { modes, .. } | Self::X264Pass { modes } => {
                modes.iter().map(|(m, _)| *m).collect()
            }
            Self::SvtAv1 => vec![
                RateControlMode::Vbr,
                RateControlMode::Cqp,
                RateControlMode::Qvbr,
            ],
            Self::Fixed => vec![RateControlMode::Cbr],
        }
    }

    pub fn enum_nick_for(&self, mode: RateControlMode) -> Option<(&'static str, &str)> {
        match self {
            Self::EnumProp { prop, modes } => modes
                .iter()
                .find(|(m, _)| *m == mode)
                .map(|(_, nick)| (*prop, nick.as_str())),
            Self::X264Pass { modes } => modes
                .iter()
                .find(|(m, _)| *m == mode)
                .map(|(_, nick)| ("pass", nick.as_str())),
            Self::SvtAv1 | Self::Fixed => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredEncoder {
    pub codec: VideoCodec,
    pub factory_name: String,
    pub display_name: String,
    pub kind: EncoderBackendKind,
    pub priority: u32,
    pub rate_control_modes: Vec<RateControlMode>,
    pub rc_strategy: RateControlStrategy,
    pub rate_control_live: bool,
    pub bitrate_spec: Option<BitrateSpec>,
    pub speed_spec: Option<SpeedPresetSpec>,
    pub qp_spec: Option<QpSpec>,
    pub va_postproc_factory: Option<String>,
    pub raw_format: &'static str,
}

impl DiscoveredEncoder {
    pub fn bitrate_is_live(&self) -> bool {
        self.bitrate_spec.as_ref().is_some_and(|s| s.live)
    }

    pub fn supports_rate_control(&self, mode: RateControlMode) -> bool {
        self.rate_control_modes.contains(&mode)
    }

    pub fn effective_rate_control(&self, requested: RateControlMode) -> RateControlMode {
        if self.supports_rate_control(requested) {
            requested
        } else {
            self.rate_control_modes
                .first()
                .copied()
                .unwrap_or(RateControlMode::Cbr)
        }
    }

    pub fn default_speed(&self) -> Option<u32> {
        self.speed_spec.as_ref().map(|s| s.default_value)
    }

    pub fn default_qp(&self) -> Option<u32> {
        self.qp_spec.as_ref().map(|q| q.default_value)
    }

    pub fn short_label(&self) -> String {
        format!("{} ({})", self.factory_name, self.kind.label())
    }
}

#[derive(Debug, Clone, Default)]
pub struct EncoderRegistry {
    by_codec: BTreeMap<u8, Vec<DiscoveredEncoder>>,
}

impl EncoderRegistry {
    pub fn discover() -> Result<Self> {
        gst::init().context("failed to initialize GStreamer")?;
        let mut by_codec: BTreeMap<u8, Vec<DiscoveredEncoder>> = BTreeMap::new();

        let factories = gst::ElementFactory::factories_with_type(
            gst::ElementFactoryType::ENCODER | gst::ElementFactoryType::VIDEO_ENCODER,
            gst::Rank::NONE,
        );

        for factory in factories {
            let name = factory.name().to_string();
            let Some((codec, kind, priority)) = classify_factory(&name) else {
                continue;
            };
            let Ok(elem) = factory.create().build() else {
                continue;
            };
            let display_name = factory.longname().to_string();
            let info = probe_encoder_element(&name, &display_name, codec, kind, priority, &elem);
            by_codec.entry(codec.id()).or_default().push(info);
        }

        for list in by_codec.values_mut() {
            list.sort_by(|a, b| (a.priority, &a.factory_name).cmp(&(b.priority, &b.factory_name)));
        }

        Ok(Self { by_codec })
    }

    pub fn encoders_for(&self, codec: VideoCodec) -> &[DiscoveredEncoder] {
        self.by_codec
            .get(&codec.id())
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    pub fn supported_codecs(&self) -> Vec<VideoCodec> {
        VideoCodec::ALL
            .into_iter()
            .filter(|&c| !self.encoders_for(c).is_empty())
            .collect()
    }

    pub fn has_codec(&self, codec: VideoCodec) -> bool {
        !self.encoders_for(codec).is_empty()
    }

    pub fn resolve(
        &self,
        codec: VideoCodec,
        preferred_factory: Option<&str>,
    ) -> Option<&DiscoveredEncoder> {
        let list = self.encoders_for(codec);
        if let Some(pref) = preferred_factory
            && let Some(found) = list.iter().find(|e| e.factory_name == pref)
        {
            return Some(found);
        }
        list.first()
    }

    pub fn find_factory(&self, factory_name: &str) -> Option<&DiscoveredEncoder> {
        self.by_codec
            .values()
            .flatten()
            .find(|e| e.factory_name == factory_name)
    }

    /// Build a synthetic registry for unit tests without touching GStreamer.
    pub fn from_entries(entries: Vec<DiscoveredEncoder>) -> Self {
        let mut by_codec: BTreeMap<u8, Vec<DiscoveredEncoder>> = BTreeMap::new();
        for e in entries {
            by_codec.entry(e.codec.id()).or_default().push(e);
        }
        for list in by_codec.values_mut() {
            list.sort_by(|a, b| (a.priority, &a.factory_name).cmp(&(b.priority, &b.factory_name)));
        }
        Self { by_codec }
    }
}

fn parse_indexed_factory<'a>(name: &'a str, prefix: &str, suffix: &str) -> Option<&'a str> {
    let digits = name.strip_prefix(prefix)?.strip_suffix(suffix)?;
    if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
        Some(digits)
    } else {
        None
    }
}

fn classify_factory(name: &str) -> Option<(VideoCodec, EncoderBackendKind, u32)> {
    match name {
        // AV1
        "vaav1enc" => Some((VideoCodec::Av1, EncoderBackendKind::VaApi, 10)),
        "nvav1enc" => Some((VideoCodec::Av1, EncoderBackendKind::Nvenc, 20)),
        "vulkanav1enc" => Some((VideoCodec::Av1, EncoderBackendKind::Vulkan, 30)),
        "svtav1enc" => Some((VideoCodec::Av1, EncoderBackendKind::Software, 60)),
        "rav1enc" => Some((VideoCodec::Av1, EncoderBackendKind::Software, 70)),
        "av1enc" => Some((VideoCodec::Av1, EncoderBackendKind::Software, 80)),
        // H.265 / HEVC
        "vah265enc" => Some((VideoCodec::H265, EncoderBackendKind::VaApi, 10)),
        "nvh265enc" => Some((VideoCodec::H265, EncoderBackendKind::Nvenc, 20)),
        "vulkanh265enc" => Some((VideoCodec::H265, EncoderBackendKind::Vulkan, 30)),
        "x265enc" => Some((VideoCodec::H265, EncoderBackendKind::Software, 60)),
        // H.264 / AVC
        "vah264enc" => Some((VideoCodec::H264, EncoderBackendKind::VaApi, 10)),
        "nvh264enc" => Some((VideoCodec::H264, EncoderBackendKind::Nvenc, 20)),
        "vulkanh264enc" => Some((VideoCodec::H264, EncoderBackendKind::Vulkan, 30)),
        "x264enc" => Some((VideoCodec::H264, EncoderBackendKind::Software, 60)),
        "openh264enc" => Some((VideoCodec::H264, EncoderBackendKind::Software, 70)),
        // VP9
        "vavp9enc" => Some((VideoCodec::Vp9, EncoderBackendKind::VaApi, 10)),
        "vp9enc" => Some((VideoCodec::Vp9, EncoderBackendKind::Software, 60)),
        _ => {
            if parse_indexed_factory(name, "varenderD", "av1enc").is_some() {
                return Some((VideoCodec::Av1, EncoderBackendKind::VaApi, 40));
            }
            if parse_indexed_factory(name, "varenderD", "h265enc").is_some() {
                return Some((VideoCodec::H265, EncoderBackendKind::VaApi, 40));
            }
            if parse_indexed_factory(name, "varenderD", "h264enc").is_some() {
                return Some((VideoCodec::H264, EncoderBackendKind::VaApi, 40));
            }
            if parse_indexed_factory(name, "varenderD", "vp9enc").is_some() {
                return Some((VideoCodec::Vp9, EncoderBackendKind::VaApi, 40));
            }
            if parse_indexed_factory(name, "vulkanav1device", "enc").is_some() {
                return Some((VideoCodec::Av1, EncoderBackendKind::Vulkan, 35));
            }
            if parse_indexed_factory(name, "vulkanh265device", "enc").is_some() {
                return Some((VideoCodec::H265, EncoderBackendKind::Vulkan, 35));
            }
            if parse_indexed_factory(name, "vulkanh264device", "enc").is_some() {
                return Some((VideoCodec::H264, EncoderBackendKind::Vulkan, 35));
            }
            None
        }
    }
}

fn matching_va_postproc(factory_name: &str, kind: EncoderBackendKind) -> Option<String> {
    if kind != EncoderBackendKind::VaApi {
        return None;
    }
    let digits = parse_indexed_factory(factory_name, "varenderD", "av1enc")
        .or_else(|| parse_indexed_factory(factory_name, "varenderD", "h265enc"))
        .or_else(|| parse_indexed_factory(factory_name, "varenderD", "h264enc"))
        .or_else(|| parse_indexed_factory(factory_name, "varenderD", "vp9enc"));
    let candidate = match digits {
        Some(n) => format!("varenderD{n}postproc"),
        None => "vapostproc".to_string(),
    };
    gst::ElementFactory::find(&candidate).map(|_| candidate)
}

fn is_live_mutable(pspec: &glib::ParamSpec) -> bool {
    let flags = pspec.flags();
    flags.contains(gst::PARAM_FLAG_MUTABLE_PLAYING)
}

fn enum_nicks(pspec: &glib::ParamSpec) -> Vec<String> {
    let Some(enum_class) = glib::EnumClass::with_type(pspec.value_type()) else {
        return Vec::new();
    };
    enum_class
        .values()
        .iter()
        .map(|v| v.nick().to_ascii_lowercase())
        .collect()
}

fn uint_range(pspec: &glib::ParamSpec) -> Option<(u32, u32)> {
    if let Ok(u) = pspec.clone().downcast::<glib::ParamSpecUInt>() {
        Some((u.minimum(), u.maximum()))
    } else if let Ok(i) = pspec.clone().downcast::<glib::ParamSpecInt>() {
        Some((i.minimum().max(0) as u32, i.maximum().max(0) as u32))
    } else {
        None
    }
}

fn is_signed_int_prop(pspec: &glib::ParamSpec) -> bool {
    matches!(pspec.value_type(), glib::Type::I32 | glib::Type::I64)
}

fn enum_values(pspec: &glib::ParamSpec) -> Vec<(i32, String)> {
    let Some(enum_class) = glib::EnumClass::with_type(pspec.value_type()) else {
        return Vec::new();
    };
    enum_class
        .values()
        .iter()
        .map(|v| (v.value(), v.nick().to_ascii_lowercase()))
        .collect()
}

fn probe_qp_spec(elem: &gst::Element, codec: VideoCodec) -> Option<QpSpec> {
    if let Some(p) = elem.find_property("qp") {
        return uint_range(&p).map(|(min, max)| QpSpec {
            props: QpProps::Single("qp"),
            min,
            max,
            default_value: if codec == VideoCodec::Av1 { 128 } else { 26 }.clamp(min, max),
            live: is_live_mutable(&p),
        });
    }
    for (i_name, p_name, b_name) in [("qp-i", "qp-p", "qp-b"), ("qpi", "qpp", "qpb")] {
        if let (Some(pi), Some(pp)) = (elem.find_property(i_name), elem.find_property(p_name)) {
            let pb = elem.find_property(b_name);
            let b = pb.as_ref().map(|_| b_name);
            let live = is_live_mutable(&pi)
                && is_live_mutable(&pp)
                && pb.as_ref().is_none_or(is_live_mutable);
            return uint_range(&pi).map(|(min, max)| QpSpec {
                props: QpProps::PerFrame {
                    i: i_name,
                    p: p_name,
                    b,
                },
                min,
                max,
                default_value: 26u32.clamp(min, max),
                live,
            });
        }
    }
    if let Some(p) = elem.find_property("crf") {
        return uint_range(&p).map(|(min, max)| QpSpec {
            props: QpProps::Single("crf"),
            min: min.max(1),
            max,
            default_value: 35u32.clamp(min.max(1), max),
            live: is_live_mutable(&p),
        });
    }
    if let Some(p) = elem.find_property("cq-level") {
        return uint_range(&p).map(|(min, max)| QpSpec {
            props: QpProps::Single("cq-level"),
            min,
            max,
            default_value: 30u32.clamp(min, max),
            live: is_live_mutable(&p),
        });
    }
    if let Some(p) = elem.find_property("quantizer") {
        return uint_range(&p).map(|(min, max)| QpSpec {
            props: QpProps::Single("quantizer"),
            min: min.max(1),
            max,
            default_value: 26u32.clamp(min.max(1), max),
            live: is_live_mutable(&p),
        });
    }
    None
}

fn probe_rc_strategy(factory_name: &str, elem: &gst::Element) -> (RateControlStrategy, bool) {
    // Handle openh264enc before the generic `rate-control` branch because its enum
    // nicks (`quality`, `bitrate`, `buffer`, `off`) do not match `RateControlMode::gst_nick()`.
    if factory_name == "openh264enc"
        && let Some(rc_prop) = elem.find_property("rate-control")
    {
        let nicks = enum_nicks(&rc_prop);
        if nicks.iter().any(|n| n == "bitrate") {
            return (
                RateControlStrategy::EnumProp {
                    prop: "rate-control",
                    modes: vec![(RateControlMode::Cbr, "bitrate".to_string())],
                },
                is_live_mutable(&rc_prop),
            );
        }
        return (RateControlStrategy::Fixed, false);
    }
    if let Some((prop_name, rc_prop)) = elem
        .find_property("rate-control")
        .map(|p| ("rate-control", p))
        .or_else(|| elem.find_property("rc-mode").map(|p| ("rc-mode", p)))
    {
        let live = is_live_mutable(&rc_prop);
        let nicks = enum_nicks(&rc_prop);
        let mut modes = Vec::new();
        for mode in RateControlMode::ALL {
            if let Some(nick) = nicks.iter().find(|n| n.as_str() == mode.gst_nick()) {
                modes.push((mode, nick.clone()));
            }
        }
        return if modes.is_empty() {
            (RateControlStrategy::Fixed, false)
        } else {
            (
                RateControlStrategy::EnumProp {
                    prop: prop_name,
                    modes,
                },
                live,
            )
        };
    }
    if factory_name == "svtav1enc" {
        return (RateControlStrategy::SvtAv1, false);
    }
    if factory_name == "vp9enc"
        && let Some(eu) = elem.find_property("end-usage")
    {
        let live = is_live_mutable(&eu);
        let nicks = enum_nicks(&eu);
        let mut modes = Vec::new();
        for (mode, target_nick) in [
            (RateControlMode::Cbr, "cbr"),
            (RateControlMode::Vbr, "vbr"),
            (RateControlMode::Qvbr, "cq"),
        ] {
            if nicks.iter().any(|n| n == target_nick) {
                modes.push((mode, target_nick.to_string()));
            }
        }
        return if modes.is_empty() {
            (RateControlStrategy::Fixed, false)
        } else {
            (
                RateControlStrategy::EnumProp {
                    prop: "end-usage",
                    modes,
                },
                live,
            )
        };
    }
    if factory_name == "av1enc"
        && let Some(eu) = elem.find_property("end-usage")
    {
        // libaom av1enc exposes no single QP/CRF/CQ target property, so only advertise CBR/VBR.
        let live = is_live_mutable(&eu);
        let nicks = enum_nicks(&eu);
        let mut modes = Vec::new();
        for (mode, target_nick) in [(RateControlMode::Cbr, "cbr"), (RateControlMode::Vbr, "vbr")] {
            if nicks.iter().any(|n| n == target_nick) {
                modes.push((mode, target_nick.to_string()));
            }
        }
        return if modes.is_empty() {
            (RateControlStrategy::Fixed, false)
        } else {
            (
                RateControlStrategy::EnumProp {
                    prop: "end-usage",
                    modes,
                },
                live,
            )
        };
    }
    if factory_name == "x264enc"
        && let Some(pass) = elem.find_property("pass")
    {
        let nicks = enum_nicks(&pass);
        let mut modes = Vec::new();
        for (mode, target_nick) in [
            (RateControlMode::Cbr, "cbr"),
            (RateControlMode::Cqp, "quant"),
        ] {
            if nicks.iter().any(|n| n == target_nick) {
                modes.push((mode, target_nick.to_string()));
            }
        }
        return if modes.is_empty() {
            (RateControlStrategy::Fixed, false)
        } else {
            (RateControlStrategy::X264Pass { modes }, false)
        };
    }
    // x265enc and unrecognized encoders: expose fixed CBR only so UI never advertises dead modes.
    (RateControlStrategy::Fixed, false)
}

fn probe_encoder_element(
    factory_name: &str,
    display_name: &str,
    codec: VideoCodec,
    kind: EncoderBackendKind,
    priority: u32,
    elem: &gst::Element,
) -> DiscoveredEncoder {
    let (rc_strategy, rate_control_live) = probe_rc_strategy(factory_name, elem);
    let rate_control_modes = rc_strategy.supported_modes();

    let bitrate_spec = elem
        .find_property("bitrate")
        .map(|p| ("bitrate", p))
        .or_else(|| {
            elem.find_property("target-bitrate")
                .map(|p| ("target-bitrate", p))
        })
        .and_then(|(prop_name, p)| {
            let (min, max) = uint_range(&p)?;
            let unit = if matches!(factory_name, "vp9enc" | "rav1enc" | "openh264enc") {
                BitrateUnit::Bps
            } else {
                BitrateUnit::Kbps
            };
            Some(BitrateSpec {
                property: prop_name,
                unit,
                signed: is_signed_int_prop(&p),
                min,
                max,
                live: is_live_mutable(&p),
            })
        });

    let speed_spec = if let Some(p) = elem.find_property("target-usage") {
        uint_range(&p).map(|(min, max)| SpeedPresetSpec {
            property: "target-usage",
            kind: SpeedPresetKind::Numeric,
            min,
            max,
            default_value: 6u32.clamp(min, max),
            live: is_live_mutable(&p),
            lower_is_better_quality: true,
        })
    } else if let Some(p) = elem.find_property("preset") {
        uint_range(&p).map(|(min, max)| SpeedPresetSpec {
            property: "preset",
            kind: SpeedPresetKind::Numeric,
            min,
            max,
            default_value: 10u32.clamp(min, max),
            live: is_live_mutable(&p),
            lower_is_better_quality: true,
        })
    } else if let Some(p) = elem.find_property("cpu-used") {
        uint_range(&p).map(|(min, max)| SpeedPresetSpec {
            property: "cpu-used",
            kind: SpeedPresetKind::Numeric,
            min,
            max,
            default_value: 8u32.clamp(min, max),
            live: is_live_mutable(&p),
            lower_is_better_quality: true,
        })
    } else if let Some(p) = elem.find_property("quality") {
        uint_range(&p).map(|(min, max)| SpeedPresetSpec {
            property: "quality",
            kind: SpeedPresetKind::Numeric,
            min,
            max,
            default_value: 2u32.clamp(min, max),
            live: is_live_mutable(&p),
            lower_is_better_quality: false,
        })
    } else if let Some(p) = elem.find_property("speed-preset") {
        let evs = enum_values(&p);
        if !evs.is_empty() {
            let numeric_vals: Vec<u32> = evs
                .iter()
                .filter_map(|(v, _)| (*v >= 1).then_some(*v as u32))
                .collect();
            let min = numeric_vals.iter().copied().min().unwrap_or(1);
            let max = numeric_vals.iter().copied().max().unwrap_or(9);
            Some(SpeedPresetSpec {
                property: "speed-preset",
                kind: SpeedPresetKind::Enum(evs),
                min,
                max,
                default_value: 1u32.clamp(min, max),
                live: is_live_mutable(&p),
                lower_is_better_quality: false,
            })
        } else {
            uint_range(&p).map(|(min, max)| SpeedPresetSpec {
                property: "speed-preset",
                kind: SpeedPresetKind::Numeric,
                min,
                max,
                default_value: 6u32.clamp(min, max),
                live: is_live_mutable(&p),
                lower_is_better_quality: true,
            })
        }
    } else {
        None
    };

    let qp_spec = probe_qp_spec(elem, codec);
    let va_postproc_factory = matching_va_postproc(factory_name, kind);
    let raw_format = match kind {
        EncoderBackendKind::VaApi | EncoderBackendKind::Vulkan | EncoderBackendKind::Nvenc => {
            "NV12"
        }
        EncoderBackendKind::Software => "I420",
    };

    DiscoveredEncoder {
        codec,
        factory_name: factory_name.to_string(),
        display_name: display_name.to_string(),
        kind,
        priority,
        rate_control_modes,
        rc_strategy,
        rate_control_live,
        bitrate_spec,
        speed_spec,
        qp_spec,
        va_postproc_factory,
        raw_format,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_enc(codec: VideoCodec, name: &str, priority: u32) -> DiscoveredEncoder {
        DiscoveredEncoder {
            codec,
            factory_name: name.into(),
            display_name: name.into(),
            kind: EncoderBackendKind::Software,
            priority,
            rate_control_modes: vec![RateControlMode::Cbr],
            rc_strategy: RateControlStrategy::Fixed,
            rate_control_live: false,
            bitrate_spec: None,
            speed_spec: None,
            qp_spec: None,
            va_postproc_factory: None,
            raw_format: "I420",
        }
    }

    #[test]
    fn classifies_va_vulkan_nvenc_and_software_factories() {
        assert_eq!(
            classify_factory("vaav1enc"),
            Some((VideoCodec::Av1, EncoderBackendKind::VaApi, 10))
        );
        assert_eq!(
            classify_factory("varenderD129h265enc"),
            Some((VideoCodec::H265, EncoderBackendKind::VaApi, 40))
        );
        assert_eq!(
            classify_factory("vulkanh264device1enc"),
            Some((VideoCodec::H264, EncoderBackendKind::Vulkan, 35))
        );
        assert_eq!(
            classify_factory("svtav1enc"),
            Some((VideoCodec::Av1, EncoderBackendKind::Software, 60))
        );
        assert_eq!(
            classify_factory("vp9enc"),
            Some((VideoCodec::Vp9, EncoderBackendKind::Software, 60))
        );
        assert_eq!(classify_factory("opusenc"), None);
        // Negative cases: empty or non-numeric device indices must be rejected.
        assert_eq!(classify_factory("varenderDav1enc"), None);
        assert_eq!(classify_factory("vulkanh264deviceenc"), None);
        assert_eq!(classify_factory("vulkanh264deviceXenc"), None);
    }

    #[test]
    fn registry_sorts_resolves_and_strategy_never_emits_unverified_nicks() {
        let reg = EncoderRegistry::from_entries(vec![
            mk_enc(VideoCodec::Av1, "svtav1enc", 60),
            mk_enc(VideoCodec::Av1, "vaav1enc", 10),
            mk_enc(VideoCodec::Vp9, "vp9enc", 60),
        ]);
        assert_eq!(
            reg.supported_codecs(),
            vec![VideoCodec::Av1, VideoCodec::Vp9]
        );
        assert_eq!(
            reg.resolve(VideoCodec::Av1, None).unwrap().factory_name,
            "vaav1enc"
        );
        assert_eq!(
            reg.resolve(VideoCodec::Av1, Some("svtav1enc"))
                .unwrap()
                .factory_name,
            "svtav1enc"
        );
        // Missing override falls back to highest-priority encoder.
        assert_eq!(
            reg.resolve(VideoCodec::Av1, Some("nonexistent"))
                .unwrap()
                .factory_name,
            "vaav1enc"
        );
        assert!(reg.find_factory("vp9enc").is_some());
        assert!(reg.find_factory("missing").is_none());

        let strat = RateControlStrategy::Fixed;
        assert_eq!(strat.supported_modes(), vec![RateControlMode::Cbr]);
        assert_eq!(strat.enum_nick_for(RateControlMode::Cbr), None);
        let e = RateControlStrategy::EnumProp {
            prop: "rate-control",
            modes: vec![(RateControlMode::Vbr, "vbr".into())],
        };
        assert_eq!(e.enum_nick_for(RateControlMode::Cbr), None);
        assert_eq!(
            e.enum_nick_for(RateControlMode::Vbr),
            Some(("rate-control", "vbr"))
        );
    }
}
