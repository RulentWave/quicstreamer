use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use serde_json::Value;
use tokio::process::Command;

const SUBPROCESS_TIMEOUT: Duration = Duration::from_secs(2);

pub fn default_capture_node_name() -> String {
    format!("quicstreamer-audio-capture-{}", std::process::id())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum AudioNodeKind {
    /// `Audio/Sink` — captured via its monitor ports (`stream.capture.sink = true`).
    Sink,
    /// `Stream/Output/Audio` — direct capture of a running application's output stream.
    App,
    /// `Audio/Source` / `Audio/Source/Virtual` — microphone or virtual audio source.
    Source,
}

impl AudioNodeKind {
    pub const fn capture_sink(self) -> bool {
        matches!(self, Self::Sink)
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Sink => "Sink monitor",
            Self::App => "App",
            Self::Source => "Source",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioTargetNode {
    pub id: u32,
    pub serial: Option<u64>,
    pub kind: AudioNodeKind,
    pub name: String,
    pub display_name: String,
    pub binary: Option<String>,
}

impl AudioTargetNode {
    /// Value to pass to PipeWire's `target-object` property.
    ///
    /// WirePlumber resolves numeric `target-object` values by `object.serial` and
    /// string values by `node.name` / `object.path`. Using `object.serial` for
    /// application streams avoids ambiguity when multiple streams share a name.
    pub fn pipewire_target(&self) -> String {
        match self.kind {
            AudioNodeKind::App => self
                .serial
                .map(|s| s.to_string())
                .unwrap_or_else(|| self.name.clone()),
            AudioNodeKind::Sink | AudioNodeKind::Source => self.name.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioTargetSpec {
    pub target_object: String,
    pub capture_sink: bool,
    pub label: String,
}

impl AudioTargetSpec {
    pub fn from_node(node: &AudioTargetNode) -> Self {
        Self {
            target_object: node.pipewire_target(),
            capture_sink: node.kind.capture_sink(),
            label: format!("[{}] {}", node.kind.label(), node.display_name),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioSelection {
    /// Capture the default system output sink monitor via WirePlumber.
    DefaultSinkMonitor,
    /// Capture one or more specific PipeWire nodes directly via `target-object`.
    Targets(Vec<AudioTargetSpec>),
    /// Video only — do not start an audio pipeline.
    Disabled,
}

impl AudioSelection {
    pub fn from_node(node: &AudioTargetNode) -> Self {
        Self::Targets(vec![AudioTargetSpec::from_node(node)])
    }

    pub fn from_nodes(nodes: &[&AudioTargetNode]) -> Self {
        if nodes.is_empty() {
            Self::Disabled
        } else {
            Self::Targets(
                nodes
                    .iter()
                    .map(|n| AudioTargetSpec::from_node(n))
                    .collect(),
            )
        }
    }
}

fn parse_u32_field(v: Option<&Value>) -> Option<u32> {
    v.and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok())
}

fn non_empty_prop<'a>(props: &'a Value, key: &str) -> Option<&'a str> {
    props
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

pub fn parse_pw_audio_nodes(json: &str, capture_node_name: &str) -> Result<Vec<AudioTargetNode>> {
    let items: Vec<Value> = serde_json::from_str(json).context("invalid pw-dump JSON")?;
    let mut nodes = Vec::new();

    for item in &items {
        if item.get("type").and_then(Value::as_str) != Some("PipeWire:Interface:Node") {
            continue;
        }
        let Some(id) = parse_u32_field(item.get("id")) else {
            continue;
        };
        let Some(props) = item.pointer("/info/props") else {
            continue;
        };
        let kind = match non_empty_prop(props, "media.class") {
            Some("Audio/Sink") => AudioNodeKind::Sink,
            Some("Stream/Output/Audio") => AudioNodeKind::App,
            Some("Audio/Source" | "Audio/Source/Virtual") => AudioNodeKind::Source,
            _ => continue,
        };
        let name = non_empty_prop(props, "node.name").unwrap_or("").to_string();
        if name == capture_node_name || name.starts_with("quicstreamer-") {
            continue;
        }

        let display_name = match kind {
            AudioNodeKind::App => non_empty_prop(props, "application.name")
                .or_else(|| non_empty_prop(props, "node.description"))
                .or_else(|| non_empty_prop(props, "media.name"))
                .unwrap_or(&name),
            AudioNodeKind::Sink | AudioNodeKind::Source => {
                non_empty_prop(props, "node.description")
                    .or_else(|| non_empty_prop(props, "node.nick"))
                    .unwrap_or(&name)
            }
        }
        .to_string();

        let binary = non_empty_prop(props, "application.process.binary").map(ToOwned::to_owned);
        let serial = props.get("object.serial").and_then(Value::as_u64);

        nodes.push(AudioTargetNode {
            id,
            serial,
            kind,
            name,
            display_name,
            binary,
        });
    }

    nodes.sort_by(|a, b| {
        (a.kind, a.display_name.to_ascii_lowercase(), a.id).cmp(&(
            b.kind,
            b.display_name.to_ascii_lowercase(),
            b.id,
        ))
    });
    Ok(nodes)
}

pub fn find_audio_node_index(nodes: &[AudioTargetNode], query: &str) -> Option<usize> {
    let q = query.trim();
    if q.is_empty() {
        return None;
    }
    if let Some(idx) = nodes.iter().position(|n| {
        n.id.to_string() == q || n.serial.is_some_and(|s| s.to_string() == q) || n.name == q
    }) {
        return Some(idx);
    }
    let ql = q.to_ascii_lowercase();
    nodes.iter().position(|n| {
        n.display_name.to_ascii_lowercase().contains(&ql)
            || n.name.to_ascii_lowercase().contains(&ql)
            || n.binary
                .as_deref()
                .is_some_and(|b| b.to_ascii_lowercase().contains(&ql))
    })
}

pub fn resolve_audio_target(nodes: &[AudioTargetNode], query: &str) -> Option<AudioSelection> {
    let idx = find_audio_node_index(nodes, query)?;
    Some(AudioSelection::from_node(&nodes[idx]))
}

pub fn resolve_audio_targets(
    nodes: &[AudioTargetNode],
    queries: &[String],
) -> Result<AudioSelection, String> {
    let mut specs: Vec<AudioTargetSpec> = Vec::new();
    for query in queries {
        let q = query.trim();
        if q.is_empty() {
            continue;
        }
        let Some(idx) = find_audio_node_index(nodes, q) else {
            return Err(q.to_string());
        };
        let spec = AudioTargetSpec::from_node(&nodes[idx]);
        if !specs.iter().any(|s| s.target_object == spec.target_object) {
            specs.push(spec);
        }
    }
    if specs.is_empty() {
        Ok(AudioSelection::Disabled)
    } else {
        Ok(AudioSelection::Targets(specs))
    }
}

async fn run_command_with_timeout(program: &str, args: &[&str]) -> Result<std::process::Output> {
    let mut cmd = Command::new(program);
    cmd.args(args).kill_on_drop(true);
    let out = tokio::time::timeout(SUBPROCESS_TIMEOUT, cmd.output())
        .await
        .with_context(|| format!("{program} timed out after {SUBPROCESS_TIMEOUT:?}"))?
        .with_context(|| format!("failed to execute {program}"))?;
    Ok(out)
}

pub async fn list_audio_nodes(capture_node_name: &str) -> Result<Vec<AudioTargetNode>> {
    let out = run_command_with_timeout("pw-dump", &[]).await?;
    if !out.status.success() {
        return Err(anyhow!(
            "pw-dump exited with {}: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    let text = String::from_utf8(out.stdout).context("pw-dump output was not UTF-8")?;
    parse_pw_audio_nodes(&text, capture_node_name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_sinks_apps_sources_filters_self_sorts_and_skips_overflow_ids() {
        let sample = serde_json::json!([
            {
                "id": 4294967297u64,
                "type": "PipeWire:Interface:Node",
                "info": { "props": { "media.class": "Audio/Sink", "node.name": "overflow" } }
            },
            {
                "id": 77,
                "type": "PipeWire:Interface:Node",
                "info": { "props": {
                    "media.class": "Audio/Source/Virtual",
                    "node.name": "easyeffects_source",
                    "node.description": "Easy Effects Source",
                    "object.serial": 177
                }}
            },
            {
                "id": 54,
                "type": "PipeWire:Interface:Node",
                "info": { "props": {
                    "media.class": "Audio/Sink",
                    "node.name": "alsa_output.headset",
                    "node.description": "BlackShark V3 Pro",
                    "object.serial": 154
                }}
            },
            {
                "id": 76,
                "type": "PipeWire:Interface:Node",
                "info": { "props": {
                    "media.class": "Audio/Sink",
                    "node.name": "easyeffects_sink",
                    "node.description": "Easy Effects Sink",
                    "object.serial": 176
                }}
            },
            {
                "id": 213,
                "type": "PipeWire:Interface:Node",
                "info": { "props": {
                    "media.class": "Stream/Output/Audio",
                    "node.name": "PengVIn",
                    "application.name": "PengVIn",
                    "application.process.binary": "pengvin-bin",
                    "object.serial": 913
                }}
            },
            {
                "id": 126,
                "type": "PipeWire:Interface:Node",
                "info": { "props": {
                    "media.class": "Stream/Output/Audio",
                    "node.name": "ringrtc",
                    "application.name": "ringrtc",
                    "application.process.binary": "signal-desktop",
                    "object.serial": 826
                }}
            },
            {
                "id": 999,
                "type": "PipeWire:Interface:Node",
                "info": { "props": {
                    "media.class": "Stream/Input/Audio",
                    "node.name": "qs-cap-self"
                }}
            },
            {
                "id": 1000,
                "type": "PipeWire:Interface:Node",
                "info": { "props": {
                    "media.class": "Audio/Sink",
                    "node.name": "quicstreamer-temp-sink"
                }}
            },
            {
                "id": 1001,
                "type": "PipeWire:Interface:Port",
                "info": { "props": { "node.id": 54 } }
            }
        ])
        .to_string();

        let nodes = parse_pw_audio_nodes(&sample, "qs-cap-self").unwrap();
        assert_eq!(nodes.len(), 5);
        // Sorted by kind (Sink -> App -> Source), then display_name case-insensitively.
        assert_eq!(nodes[0].id, 54);
        assert_eq!(nodes[0].kind, AudioNodeKind::Sink);
        assert_eq!(nodes[1].id, 76);
        assert_eq!(nodes[1].kind, AudioNodeKind::Sink);
        assert_eq!(nodes[2].id, 213);
        assert_eq!(nodes[2].kind, AudioNodeKind::App);
        assert_eq!(nodes[3].id, 126);
        assert_eq!(nodes[3].kind, AudioNodeKind::App);
        assert_eq!(nodes[4].id, 77);
        assert_eq!(nodes[4].kind, AudioNodeKind::Source);

        // App targets resolve to object.serial; Sink/Source targets resolve to node.name.
        assert_eq!(nodes[0].pipewire_target(), "alsa_output.headset");
        assert_eq!(nodes[2].pipewire_target(), "913");
        assert_eq!(nodes[4].pipewire_target(), "easyeffects_source");
    }

    #[test]
    fn resolves_audio_target_by_exact_id_serial_name_and_substring() {
        let nodes = vec![
            AudioTargetNode {
                id: 54,
                serial: Some(154),
                kind: AudioNodeKind::Sink,
                name: "alsa_output.headset".into(),
                display_name: "BlackShark V3 Pro".into(),
                binary: None,
            },
            AudioTargetNode {
                id: 213,
                serial: Some(913),
                kind: AudioNodeKind::App,
                name: "PengVIn".into(),
                display_name: "PengVIn".into(),
                binary: Some("pengvin-game".into()),
            },
            AudioTargetNode {
                id: 77,
                serial: Some(177),
                kind: AudioNodeKind::Source,
                name: "easyeffects_source".into(),
                display_name: "Easy Effects Source".into(),
                binary: None,
            },
        ];

        assert_eq!(resolve_audio_target(&nodes, "   "), None);
        assert_eq!(resolve_audio_target(&nodes, "missing"), None);

        assert_eq!(
            resolve_audio_target(&nodes, "easyeffects_source"),
            Some(AudioSelection::Targets(vec![AudioTargetSpec {
                target_object: "easyeffects_source".into(),
                capture_sink: false,
                label: "[Source] Easy Effects Source".into(),
            }]))
        );
        assert_eq!(
            resolve_audio_target(&nodes, "54"),
            Some(AudioSelection::Targets(vec![AudioTargetSpec {
                target_object: "alsa_output.headset".into(),
                capture_sink: true,
                label: "[Sink monitor] BlackShark V3 Pro".into(),
            }]))
        );
        assert_eq!(
            resolve_audio_target(&nodes, "913"),
            Some(AudioSelection::Targets(vec![AudioTargetSpec {
                target_object: "913".into(),
                capture_sink: false,
                label: "[App] PengVIn".into(),
            }]))
        );
        assert_eq!(
            resolve_audio_target(&nodes, "pengvin-game"),
            Some(AudioSelection::Targets(vec![AudioTargetSpec {
                target_object: "913".into(),
                capture_sink: false,
                label: "[App] PengVIn".into(),
            }]))
        );
        // Multi-target resolution preserves order, deduplicates, and reports missing query.
        assert_eq!(
            resolve_audio_targets(&nodes, &["54".into(), "pengvin-game".into(), "913".into()]),
            Ok(AudioSelection::Targets(vec![
                AudioTargetSpec {
                    target_object: "alsa_output.headset".into(),
                    capture_sink: true,
                    label: "[Sink monitor] BlackShark V3 Pro".into(),
                },
                AudioTargetSpec {
                    target_object: "913".into(),
                    capture_sink: false,
                    label: "[App] PengVIn".into(),
                },
            ]))
        );
        assert_eq!(
            resolve_audio_targets(&nodes, &["54".into(), "missing".into()]),
            Err("missing".into())
        );
    }
}
