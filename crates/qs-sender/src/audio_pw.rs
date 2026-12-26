use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use serde_json::Value;
use tokio::io::AsyncReadExt;
use tokio::process::Command;

const SUBPROCESS_TIMEOUT: Duration = Duration::from_secs(2);
/// Hard upper bound on `pw-dump` stdout/stderr reads (16 MiB).
const MAX_PW_DUMP_BYTES: u64 = 16 * 1024 * 1024;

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
        let serial = props.get("object.serial").and_then(Value::as_u64);
        // Reject nodes whose resulting PipeWire target object would be empty.
        let has_valid_target = match kind {
            AudioNodeKind::App => serial.is_some() || !name.is_empty(),
            AudioNodeKind::Sink | AudioNodeKind::Source => !name.is_empty(),
        };
        if !has_valid_target {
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
    Some(AudioSelection::from_node(nodes.get(idx)?))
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
        let Some(node) = nodes.get(idx) else {
            return Err(q.to_string());
        };
        let spec = AudioTargetSpec::from_node(node);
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

async fn read_bounded<R: tokio::io::AsyncRead + Unpin>(
    reader: R,
    max_bytes: u64,
) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    reader
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut buf)
        .await
        .context("failed reading helper process output")?;
    if u64::try_from(buf.len()).unwrap_or(u64::MAX) > max_bytes {
        return Err(anyhow!(
            "helper process output exceeded {max_bytes} byte limit"
        ));
    }
    Ok(buf)
}

async fn run_command_bounded_with_limit(
    program: &str,
    args: &[&str],
    max_bytes: u64,
    timeout: Duration,
) -> Result<(std::process::ExitStatus, Vec<u8>, Vec<u8>)> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let mut child = cmd
        .spawn()
        .with_context(|| format!("failed to execute {program}"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow!("{program} missing stdout pipe"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| anyhow!("{program} missing stderr pipe"))?;

    let deadline = tokio::time::Instant::now() + timeout;
    let read_res = tokio::time::timeout_at(deadline, async {
        tokio::try_join!(
            read_bounded(stdout, max_bytes),
            read_bounded(stderr, max_bytes)
        )
    })
    .await;

    match read_res {
        Ok(Ok((out, err))) => {
            let status = match tokio::time::timeout_at(deadline, child.wait()).await {
                Ok(Ok(s)) => s,
                Ok(Err(e)) => {
                    let _ = child.kill().await;
                    let _ = child.wait().await;
                    return Err(e).with_context(|| format!("failed waiting on {program}"));
                }
                Err(_) => {
                    let _ = child.kill().await;
                    let _ = child.wait().await;
                    return Err(anyhow!(
                        "{program} timed out waiting to exit after {timeout:?}"
                    ));
                }
            };
            Ok((status, out, err))
        }
        Ok(Err(err)) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            Err(err)
        }
        Err(_) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            Err(anyhow!("{program} timed out after {timeout:?}"))
        }
    }
}

async fn run_command_bounded(
    program: &str,
    args: &[&str],
) -> Result<(std::process::ExitStatus, Vec<u8>, Vec<u8>)> {
    run_command_bounded_with_limit(program, args, MAX_PW_DUMP_BYTES, SUBPROCESS_TIMEOUT).await
}

pub async fn list_audio_nodes(capture_node_name: &str) -> Result<Vec<AudioTargetNode>> {
    let (status, stdout, stderr) = run_command_bounded("pw-dump", &[]).await?;
    if !status.success() {
        return Err(anyhow!(
            "pw-dump exited with {}: {}",
            status,
            String::from_utf8_lossy(&stderr)
        ));
    }
    let text = String::from_utf8(stdout).context("pw-dump output was not UTF-8")?;
    parse_pw_audio_nodes(&text, capture_node_name)
}

#[cfg(test)]
mod tests;
