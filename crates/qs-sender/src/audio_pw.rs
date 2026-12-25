use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use serde_json::Value;
use tokio::process::Command;
use tokio::sync::watch;
use tracing::{debug, warn};

const SUBPROCESS_TIMEOUT: Duration = Duration::from_secs(2);

pub fn default_capture_node_name() -> String {
    format!("quicstreamer-audio-capture-{}", std::process::id())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioPort {
    pub id: u32,
    pub name: String,
    pub channel: String,
    pub direction: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioAppNode {
    pub id: u32,
    pub serial: Option<u64>,
    pub app_name: String,
    pub node_name: String,
    pub binary: Option<String>,
    pub output_ports: Vec<AudioPort>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PwLink {
    pub id: u32,
    pub output_port: u32,
    pub input_port: u32,
}

#[derive(Debug, Clone, Default)]
pub struct PwGraph {
    pub playback_apps: Vec<AudioAppNode>,
    pub capture_input_ports: Vec<AudioPort>,
    pub links: Vec<PwLink>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioSelection {
    ExcludeApps(Vec<String>),
    SingleApp(String),
    SystemMonitor,
    Disabled,
}

fn parse_u32_field(v: Option<&Value>) -> Option<u32> {
    v.and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok())
}

pub fn parse_pw_dump(json: &str, capture_node_name: &str) -> Result<PwGraph> {
    let items: Vec<Value> = serde_json::from_str(json).context("invalid pw-dump JSON")?;

    let mut nodes: BTreeMap<u32, AudioAppNode> = BTreeMap::new();
    let mut capture_node_ids: HashSet<u32> = HashSet::new();
    let mut ports_by_node: BTreeMap<u32, Vec<AudioPort>> = BTreeMap::new();
    let mut links = Vec::new();

    for item in &items {
        let obj_type = item.get("type").and_then(Value::as_str).unwrap_or("");
        let Some(id) = parse_u32_field(item.get("id")) else {
            continue;
        };
        let props = item.pointer("/info/props");

        match obj_type {
            "PipeWire:Interface:Node" => {
                let Some(props) = props else { continue };
                let media_class = props
                    .get("media.class")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let node_name = props
                    .get("node.name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();

                if node_name == capture_node_name {
                    capture_node_ids.insert(id);
                    continue;
                }

                if media_class == "Stream/Output/Audio" {
                    let app_name = props
                        .get("application.name")
                        .and_then(Value::as_str)
                        .or_else(|| props.get("node.description").and_then(Value::as_str))
                        .or_else(|| props.get("media.name").and_then(Value::as_str))
                        .unwrap_or(&node_name)
                        .to_string();
                    let binary = props
                        .get("application.process.binary")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned);
                    let serial = props.get("object.serial").and_then(Value::as_u64);
                    nodes.insert(
                        id,
                        AudioAppNode {
                            id,
                            serial,
                            app_name,
                            node_name,
                            binary,
                            output_ports: Vec::new(),
                        },
                    );
                }
            }
            "PipeWire:Interface:Port" => {
                let Some(props) = props else { continue };
                let Some(node_id) = parse_u32_field(props.get("node.id")) else {
                    continue;
                };
                let direction = props
                    .get("port.direction")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let name = props
                    .get("port.name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let channel = props
                    .get("audio.channel")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_ascii_uppercase();
                ports_by_node.entry(node_id).or_default().push(AudioPort {
                    id,
                    name,
                    channel,
                    direction,
                });
            }
            "PipeWire:Interface:Link" => {
                let Some(info) = item.get("info") else {
                    continue;
                };
                let out_port = parse_u32_field(info.get("output-port-id"));
                let in_port = parse_u32_field(info.get("input-port-id"));
                if let (Some(output_port), Some(input_port)) = (out_port, in_port) {
                    links.push(PwLink {
                        id,
                        output_port,
                        input_port,
                    });
                }
            }
            _ => {}
        }
    }

    let mut graph = PwGraph {
        links,
        ..PwGraph::default()
    };

    for (node_id, mut node) in nodes {
        if let Some(ports) = ports_by_node.remove(&node_id) {
            node.output_ports = ports.into_iter().filter(|p| p.direction == "out").collect();
        }
        graph.playback_apps.push(node);
    }

    for cap_id in capture_node_ids {
        if let Some(ports) = ports_by_node.remove(&cap_id) {
            graph
                .capture_input_ports
                .extend(ports.into_iter().filter(|p| p.direction == "in"));
        }
    }

    Ok(graph)
}

pub fn is_excluded(app: &AudioAppNode, excluded: &[String]) -> bool {
    let app_l = app.app_name.to_ascii_lowercase();
    let node_l = app.node_name.to_ascii_lowercase();
    let bin_l = app.binary.as_deref().unwrap_or("").to_ascii_lowercase();
    excluded.iter().any(|pat| {
        let p = pat.trim().to_ascii_lowercase();
        !p.is_empty() && (app_l.contains(&p) || node_l.contains(&p) || bin_l.contains(&p))
    })
}

pub fn matches_single_app(app: &AudioAppNode, target: &str) -> bool {
    is_excluded(app, &[target.to_string()])
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PortSide {
    Left,
    Right,
    Center,
    Unknown,
}

fn classify_port_side(port: &AudioPort) -> PortSide {
    let ch = port.channel.to_ascii_uppercase();
    match ch.as_str() {
        "FL" | "SL" | "RL" | "AUX0" => PortSide::Left,
        "FR" | "SR" | "RR" | "AUX1" => PortSide::Right,
        "MONO" | "FC" => PortSide::Center,
        _ => {
            let name_up = port.name.to_ascii_uppercase();
            if name_up.contains("_FL") || name_up.ends_with("_1") {
                PortSide::Left
            } else if name_up.contains("_FR") || name_up.ends_with("_2") {
                PortSide::Right
            } else {
                PortSide::Unknown
            }
        }
    }
}

fn find_capture_port(ports: &[AudioPort], want_left: bool) -> Option<&AudioPort> {
    let want = if want_left {
        PortSide::Left
    } else {
        PortSide::Right
    };
    ports.iter().find(|p| classify_port_side(p) == want)
}

pub fn desired_port_pairs(graph: &PwGraph, selection: &AudioSelection) -> Vec<(u32, u32)> {
    if graph.capture_input_ports.is_empty() {
        return Vec::new();
    }
    let cap_fl = find_capture_port(&graph.capture_input_ports, true);
    let cap_fr = find_capture_port(&graph.capture_input_ports, false);

    let mut pairs = Vec::new();
    for app in &graph.playback_apps {
        let include = match selection {
            AudioSelection::ExcludeApps(excluded) => !is_excluded(app, excluded),
            AudioSelection::SingleApp(target) => matches_single_app(app, target),
            AudioSelection::SystemMonitor | AudioSelection::Disabled => false,
        };
        if !include {
            continue;
        }
        for port in &app.output_ports {
            match classify_port_side(port) {
                PortSide::Left => {
                    if let Some(dst) = cap_fl {
                        pairs.push((port.id, dst.id));
                    }
                }
                PortSide::Right => {
                    if let Some(dst) = cap_fr {
                        pairs.push((port.id, dst.id));
                    }
                }
                PortSide::Center => {
                    if let Some(dst) = cap_fl {
                        pairs.push((port.id, dst.id));
                    }
                    if let Some(dst) = cap_fr {
                        pairs.push((port.id, dst.id));
                    }
                }
                PortSide::Unknown => {}
            }
        }
    }
    pairs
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

pub async fn dump_pw_graph(capture_node_name: &str) -> Result<PwGraph> {
    let out = run_command_with_timeout("pw-dump", &[]).await?;
    if !out.status.success() {
        return Err(anyhow!(
            "pw-dump exited with {}: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    let text = String::from_utf8(out.stdout).context("pw-dump output was not UTF-8")?;
    parse_pw_dump(&text, capture_node_name)
}

pub async fn list_playback_apps(capture_node_name: &str) -> Result<Vec<AudioAppNode>> {
    Ok(dump_pw_graph(capture_node_name).await?.playback_apps)
}

async fn run_pw_link(args: &[&str], warn_on_error: bool) {
    match run_command_with_timeout("pw-link", args).await {
        Ok(out) if !out.status.success() => {
            let stderr = String::from_utf8_lossy(&out.stderr);
            if warn_on_error {
                warn!(
                    "pw-link {:?} returned {}: {}",
                    args,
                    out.status,
                    stderr.trim()
                );
            } else {
                debug!(
                    "pw-link {:?} returned {}: {}",
                    args,
                    out.status,
                    stderr.trim()
                );
            }
        }
        Ok(_) => {}
        Err(err) => warn!("failed to run pw-link: {err:#}"),
    }
}

pub async fn reconcile_links_once(
    capture_node_name: &str,
    selection: &AudioSelection,
) -> Result<()> {
    let graph = dump_pw_graph(capture_node_name).await?;
    if graph.capture_input_ports.is_empty() {
        return Ok(());
    }
    let cap_ids: HashSet<u32> = graph.capture_input_ports.iter().map(|p| p.id).collect();
    let desired: HashSet<(u32, u32)> = desired_port_pairs(&graph, selection).into_iter().collect();
    let existing: HashMap<(u32, u32), u32> = graph
        .links
        .iter()
        .filter(|l| cap_ids.contains(&l.input_port))
        .map(|l| ((l.output_port, l.input_port), l.id))
        .collect();

    for (src, dst) in &desired {
        if !existing.contains_key(&(*src, *dst)) {
            let s = src.to_string();
            let d = dst.to_string();
            debug!("Linking PipeWire audio {s} -> {d}");
            run_pw_link(&[&s, &d], true).await;
        }
    }
    for ((src, dst), link_id) in &existing {
        if !desired.contains(&(*src, *dst)) {
            let id_str = link_id.to_string();
            debug!("Unlinking PipeWire audio link {id_str} ({src} -> {dst})");
            run_pw_link(&["-d", &id_str], true).await;
        }
    }
    Ok(())
}

/// Spawns a background task that keeps PipeWire links synced for selective audio capture.
pub fn spawn_audio_link_manager(
    capture_node_name: String,
    selection: AudioSelection,
    mut shutdown: watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        if !matches!(
            selection,
            AudioSelection::ExcludeApps(_) | AudioSelection::SingleApp(_)
        ) {
            return;
        }
        if *shutdown.borrow() {
            return;
        }
        let mut ticker = tokio::time::interval(Duration::from_millis(1500));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = ticker.tick() => {
                    if let Err(err) = reconcile_links_once(&capture_node_name, &selection).await {
                        debug!("PipeWire link sync error: {err:#}");
                    }
                }
                _ = shutdown.changed() => {
                    if *shutdown.borrow() {
                        break;
                    }
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const CAP_A: &str = "quicstreamer-audio-capture-111";

    const SAMPLE_DUMP: &str = r#"[
      {
        "id": 40,
        "type": "PipeWire:Interface:Node",
        "info": { "props": { "media.class": "Stream/Output/Audio", "application.name": "Discord", "node.name": "WEBRTC VoiceEngine", "application.process.binary": "Discord" } }
      },
      {
        "id": 41,
        "type": "PipeWire:Interface:Port",
        "info": { "props": { "node.id": 40, "port.direction": "out", "port.name": "output_FL", "audio.channel": "FL" } }
      },
      {
        "id": 42,
        "type": "PipeWire:Interface:Port",
        "info": { "props": { "node.id": 40, "port.direction": "out", "port.name": "output_FR", "audio.channel": "FR" } }
      },
      {
        "id": 50,
        "type": "PipeWire:Interface:Node",
        "info": { "props": { "media.class": "Stream/Output/Audio", "application.name": "Elden Ring", "node.name": "eldenring", "application.process.binary": "wine64-preloader" } }
      },
      {
        "id": 51,
        "type": "PipeWire:Interface:Port",
        "info": { "props": { "node.id": 50, "port.direction": "out", "port.name": "output_FL", "audio.channel": "FL" } }
      },
      {
        "id": 52,
        "type": "PipeWire:Interface:Port",
        "info": { "props": { "node.id": 50, "port.direction": "out", "port.name": "output_FR", "audio.channel": "FR" } }
      },
      {
        "id": 60,
        "type": "PipeWire:Interface:Node",
        "info": { "props": { "media.class": "Stream/Output/Audio", "application.name": "VoiceApp", "node.name": "voice_app" } }
      },
      {
        "id": 61,
        "type": "PipeWire:Interface:Port",
        "info": { "props": { "node.id": 60, "port.direction": "out", "port.name": "output_1", "audio.channel": "MONO" } }
      },
      {
        "id": 70,
        "type": "PipeWire:Interface:Node",
        "info": { "props": { "media.class": "Stream/Output/Audio", "application.name": "RawApp", "node.name": "raw_app" } }
      },
      {
        "id": 71,
        "type": "PipeWire:Interface:Port",
        "info": { "props": { "node.id": 70, "port.direction": "out", "port.name": "output_1", "audio.channel": "" } }
      },
      {
        "id": 72,
        "type": "PipeWire:Interface:Port",
        "info": { "props": { "node.id": 70, "port.direction": "out", "port.name": "output_2", "audio.channel": "" } }
      },
      {
        "id": 5000000000,
        "type": "PipeWire:Interface:Node",
        "info": { "props": { "media.class": "Stream/Output/Audio", "application.name": "BadId" } }
      },
      {
        "id": 90,
        "type": "PipeWire:Interface:Node",
        "info": { "props": { "media.class": "Stream/Input/Audio", "node.name": "quicstreamer-audio-capture-111" } }
      },
      {
        "id": 91,
        "type": "PipeWire:Interface:Port",
        "info": { "props": { "node.id": 90, "port.direction": "in", "port.name": "input_FL", "audio.channel": "FL" } }
      },
      {
        "id": 92,
        "type": "PipeWire:Interface:Port",
        "info": { "props": { "node.id": 90, "port.direction": "in", "port.name": "input_FR", "audio.channel": "FR" } }
      },
      {
        "id": 95,
        "type": "PipeWire:Interface:Node",
        "info": { "props": { "media.class": "Stream/Input/Audio", "node.name": "quicstreamer-audio-capture-222" } }
      },
      {
        "id": 96,
        "type": "PipeWire:Interface:Port",
        "info": { "props": { "node.id": 95, "port.direction": "in", "port.name": "input_FL", "audio.channel": "FL" } }
      },
      {
        "id": 100,
        "type": "PipeWire:Interface:Link",
        "info": { "output-port-id": 51, "input-port-id": 91 }
      }
    ]"#;

    #[test]
    fn parses_pw_dump_isolates_pid_handles_mono_numeric_and_skips_overflow_ids() {
        let graph = parse_pw_dump(SAMPLE_DUMP, CAP_A).unwrap();
        // Out-of-range u64 ID 5000000000 is skipped cleanly.
        assert_eq!(graph.playback_apps.len(), 4);
        // Only capture node matching CAP_A is selected (not -222).
        assert_eq!(graph.capture_input_ports.len(), 2);
        assert!(
            graph
                .capture_input_ports
                .iter()
                .all(|p| p.id == 91 || p.id == 92)
        );

        // Empty/whitespace patterns must not exclude everything.
        let excl = AudioSelection::ExcludeApps(vec!["discord".into(), "   ".into(), "".into()]);
        let pairs = desired_port_pairs(&graph, &excl);
        assert!(pairs.contains(&(51, 91)));
        assert!(pairs.contains(&(52, 92)));
        assert!(!pairs.contains(&(41, 91)));
        // MONO routes to both L and R.
        assert!(pairs.contains(&(61, 91)));
        assert!(pairs.contains(&(61, 92)));
        // output_1 / output_2 fallback routes cleanly.
        assert!(pairs.contains(&(71, 91)));
        assert!(pairs.contains(&(72, 92)));

        let single = AudioSelection::SingleApp("elden".into());
        assert_eq!(
            desired_port_pairs(&graph, &single),
            vec![(51, 91), (52, 92)]
        );
    }
}
