use std::collections::HashMap;
use std::io;
use std::num::NonZero;
use std::os::fd::OwnedFd;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use futures::StreamExt;
use tokio::sync::oneshot;
use zbus::{Connection, MatchRule, MessageStream, OwnedObjectPath, OwnedVariant, Variant};

const PORTAL_DEST: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const SCREENCAST_IFACE: &str = "org.freedesktop.portal.ScreenCast";
const REQUEST_IFACE: &str = "org.freedesktop.portal.Request";
const SESSION_IFACE: &str = "org.freedesktop.portal.Session";

const DBUS_CALL_TIMEOUT: Duration = Duration::from_secs(10);
const DBUS_CLOSE_TIMEOUT: Duration = Duration::from_secs(3);

static TOKEN_SEQ: AtomicU64 = AtomicU64::new(1);

fn next_token(prefix: &str) -> String {
    let n = TOKEN_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("qs_{prefix}_{}_{n}", std::process::id())
}

fn sender_segment(conn: &Connection) -> Result<String> {
    let name = conn
        .unique_name()
        .ok_or_else(|| anyhow!("D-Bus connection has no unique name"))?;
    Ok(name.as_str().trim_start_matches(':').replace('.', "_"))
}

pub fn expected_request_path(sender: &str, handle_token: &str) -> String {
    format!("/org/freedesktop/portal/desktop/request/{sender}/{handle_token}")
}

pub fn parse_stream_size(raw: Option<(i32, i32)>) -> (Option<u32>, Option<u32>) {
    match raw {
        Some((w, h)) if w > 0 && h > 0 => (Some(w as u32), Some(h as u32)),
        _ => (None, None),
    }
}

pub fn resolve_restore_token(new_token: Option<String>) -> Option<String> {
    // If Start completes without returning a new token, clear any stale token.
    new_token.filter(|t| !t.trim().is_empty())
}

async fn call_portal_request(
    conn: &Connection,
    method: &str,
    handle_token: &str,
    body: &(impl serde::Serialize + zbus::zvariant::DynamicType),
    timeout: Option<Duration>,
    cancel_rx: &mut tokio::sync::watch::Receiver<bool>,
) -> Result<HashMap<String, OwnedVariant>> {
    let sender = sender_segment(conn)?;
    let req_path = expected_request_path(&sender, handle_token);
    let rule = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender(PORTAL_DEST)
        .interface(REQUEST_IFACE)
        .member("Response")
        .path(req_path.as_str())
        .build()?;

    let mut stream = MessageStream::for_match_rule(rule, conn, NonZero::new(4))
        .await
        .context("failed to subscribe to portal Request::Response signal")?;

    let call_fut = conn.call_method(
        Some(PORTAL_DEST),
        PORTAL_PATH,
        Some(SCREENCAST_IFACE),
        method,
        body,
    );
    let reply = tokio::time::timeout(DBUS_CALL_TIMEOUT, call_fut)
        .await
        .with_context(|| format!("portal {method} D-Bus call timed out"))?
        .with_context(|| format!("portal {method} call failed"))?;

    let returned_path: OwnedObjectPath = reply.body().deserialize()?;
    if returned_path.as_str() != req_path {
        close_request_path(conn, returned_path.as_str()).await;
        return Err(anyhow!(
            "portal {method} returned unexpected request path {} (expected {})",
            returned_path.as_str(),
            req_path
        ));
    }

    let msg = tokio::select! {
        _ = async {
            loop {
                if *cancel_rx.borrow() {
                    break;
                }
                if cancel_rx.changed().await.is_err() {
                    std::future::pending::<()>().await;
                }
            }
        } => {
            close_request_path(conn, &req_path).await;
            return Err(anyhow!("portal {method} cancelled"));
        }
        res = async {
            match timeout {
                Some(t) => tokio::time::timeout(t, stream.next()).await.ok(),
                None => Some(stream.next().await),
            }
        } => match res {
            Some(Some(Ok(m))) => m,
            Some(Some(Err(e))) => {
                close_request_path(conn, &req_path).await;
                return Err(e).with_context(|| format!("portal Response error for {method}"));
            }
            Some(None) => {
                close_request_path(conn, &req_path).await;
                return Err(anyhow!("portal Response stream ended unexpectedly for {method}"));
            }
            None => {
                close_request_path(conn, &req_path).await;
                return Err(anyhow!("portal {method} Response timed out"));
            }
        }
    };

    let (code, results): (u32, HashMap<String, OwnedVariant>) = msg
        .body()
        .deserialize()
        .with_context(|| format!("failed to decode portal Response for {method}"))?;
    if code != 0 {
        return Err(anyhow!(
            "portal {method} was cancelled or rejected (response code {code})"
        ));
    }
    Ok(results)
}

async fn close_request_path(conn: &Connection, req_path: &str) {
    let fut = conn.call_method(
        Some(PORTAL_DEST),
        req_path,
        Some(REQUEST_IFACE),
        "Close",
        &(),
    );
    let _ = tokio::time::timeout(DBUS_CLOSE_TIMEOUT, fut).await;
}

async fn close_session_path(conn: &Connection, session_path: &OwnedObjectPath) {
    let fut = conn.call_method(
        Some(PORTAL_DEST),
        session_path.as_str(),
        Some(SESSION_IFACE),
        "Close",
        &(),
    );
    let _ = tokio::time::timeout(DBUS_CLOSE_TIMEOUT, fut).await;
}

pub struct ScreenCastSession {
    pub node_id: u32,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub restore_token: Option<String>,
    pub closed_rx: oneshot::Receiver<()>,
    pw_fd: OwnedFd,
    session_path: OwnedObjectPath,
    conn: Connection,
    closed_task: tokio::task::JoinHandle<()>,
    stopped: bool,
}

impl Drop for ScreenCastSession {
    fn drop(&mut self) {
        if !self.stopped {
            self.stopped = true;
            self.closed_task.abort();
        }
    }
}

impl ScreenCastSession {
    /// Open the KDE/XDG desktop portal ScreenCast dialog and return a live PipeWire node + remote fd.
    pub async fn start(
        restore_token: Option<String>,
        mut cancel_rx: tokio::sync::watch::Receiver<bool>,
    ) -> Result<Self> {
        let conn = Connection::session()
            .await
            .context("failed to connect to session D-Bus")?;

        // 1. CreateSession
        let create_token = next_token("create");
        let session_token = next_token("session");
        let mut create_opts: HashMap<&str, Variant<'_>> = HashMap::new();
        create_opts.insert("handle_token", Variant::from(create_token.as_str()));
        create_opts.insert(
            "session_handle_token",
            Variant::from(session_token.as_str()),
        );

        let create_res = call_portal_request(
            &conn,
            "CreateSession",
            &create_token,
            &(create_opts,),
            Some(DBUS_CALL_TIMEOUT),
            &mut cancel_rx,
        )
        .await?;
        let session_handle_str: String = create_res
            .get("session_handle")
            .ok_or_else(|| anyhow!("CreateSession response missing session_handle"))?
            .try_clone()?
            .try_into()?;
        let session_path = OwnedObjectPath::try_from(session_handle_str)
            .context("invalid session_handle object path")?;

        // Subscribe to Session::Closed immediately after session creation.
        let closed_rule = MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .sender(PORTAL_DEST)
            .interface(SESSION_IFACE)
            .member("Closed")
            .path(session_path.as_str())
            .build()?;
        let closed_stream =
            match MessageStream::for_match_rule(closed_rule, &conn, NonZero::new(2)).await {
                Ok(s) => s,
                Err(err) => {
                    close_session_path(&conn, &session_path).await;
                    return Err(err).context("failed to subscribe to Session::Closed");
                }
            };

        let init_res =
            Self::negotiate_stream(&conn, &session_path, restore_token, &mut cancel_rx).await;
        let (node_id, width, height, new_restore_token, pw_fd) = match init_res {
            Ok(v) => v,
            Err(err) => {
                close_session_path(&conn, &session_path).await;
                return Err(err);
            }
        };

        let (closed_tx, closed_rx) = oneshot::channel();
        let closed_task = tokio::spawn(async move {
            let mut s = closed_stream;
            if s.next().await.is_some() {
                let _ = closed_tx.send(());
            }
        });

        Ok(Self {
            node_id,
            width,
            height,
            restore_token: resolve_restore_token(new_restore_token),
            closed_rx,
            pw_fd,
            session_path,
            conn,
            closed_task,
            stopped: false,
        })
    }

    async fn negotiate_stream(
        conn: &Connection,
        session_path: &OwnedObjectPath,
        restore_token: Option<String>,
        cancel_rx: &mut tokio::sync::watch::Receiver<bool>,
    ) -> Result<(u32, Option<u32>, Option<u32>, Option<String>, OwnedFd)> {
        // 2. SelectSources (Monitor | Window, embedded cursor, persistent restore token)
        let select_token = next_token("select");
        let mut select_opts: HashMap<&str, Variant<'_>> = HashMap::new();
        select_opts.insert("handle_token", Variant::from(select_token.as_str()));
        select_opts.insert("types", Variant::from(1u32 | 2u32));
        select_opts.insert("multiple", Variant::from(false));
        select_opts.insert("cursor_mode", Variant::from(2u32));
        select_opts.insert("persist_mode", Variant::from(2u32));
        let normalized_token = resolve_restore_token(restore_token);
        if let Some(ref tok) = normalized_token {
            select_opts.insert("restore_token", Variant::from(tok.as_str()));
        }
        let _ = call_portal_request(
            conn,
            "SelectSources",
            &select_token,
            &(session_path, select_opts),
            Some(DBUS_CALL_TIMEOUT),
            cancel_rx,
        )
        .await?;

        // 3. Start (interactive picker; cancellable via cancel_rx)
        let start_token = next_token("start");
        let mut start_opts: HashMap<&str, Variant<'_>> = HashMap::new();
        start_opts.insert("handle_token", Variant::from(start_token.as_str()));
        let start_res = call_portal_request(
            conn,
            "Start",
            &start_token,
            &(session_path, "", start_opts),
            None,
            cancel_rx,
        )
        .await?;

        let new_restore_token = start_res
            .get("restore_token")
            .and_then(|v| String::try_from(v.try_clone().ok()?).ok());

        let streams_val = start_res
            .get("streams")
            .ok_or_else(|| anyhow!("Start response missing streams"))?
            .try_clone()?;
        let streams: Vec<(u32, HashMap<String, OwnedVariant>)> = streams_val
            .try_into()
            .context("failed to decode portal streams array")?;
        let (node_id, props) = streams
            .into_iter()
            .next()
            .ok_or_else(|| anyhow!("portal returned no streams"))?;

        let raw_size = props
            .get("size")
            .and_then(|v| <(i32, i32)>::try_from(v.try_clone().ok()?).ok());
        let (width, height) = parse_stream_size(raw_size);

        // 4. OpenPipeWireRemote
        let empty_opts: HashMap<&str, Variant<'_>> = HashMap::new();
        let fd_args = (session_path, empty_opts);
        let fd_fut = conn.call_method(
            Some(PORTAL_DEST),
            PORTAL_PATH,
            Some(SCREENCAST_IFACE),
            "OpenPipeWireRemote",
            &fd_args,
        );
        let fd_reply = tokio::time::timeout(DBUS_CALL_TIMEOUT, fd_fut)
            .await
            .context("OpenPipeWireRemote timed out")?
            .context("OpenPipeWireRemote call failed")?;
        let z_fd: zbus::OwnedFd = fd_reply
            .body()
            .deserialize()
            .context("failed to decode PipeWire remote fd")?;
        let pw_fd: OwnedFd = z_fd.into();

        Ok((node_id, width, height, new_restore_token, pw_fd))
    }

    /// Duplicate the master PipeWire remote fd so dynamic video pipeline restarts
    /// (e.g. AV1 -> H.264 switch) never invalidate the session fd.
    pub fn clone_pw_fd(&self) -> io::Result<OwnedFd> {
        self.pw_fd.try_clone()
    }

    pub async fn close(mut self) {
        self.stopped = true;
        self.closed_task.abort();
        close_session_path(&self.conn, &self.session_path).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_stream_size_and_restore_token_transitions() {
        assert_eq!(parse_stream_size(None), (None, None));
        assert_eq!(parse_stream_size(Some((0, 0))), (None, None));
        assert_eq!(parse_stream_size(Some((-1, 1080))), (None, None));
        assert_eq!(
            parse_stream_size(Some((1920, 1080))),
            (Some(1920), Some(1080))
        );

        assert_eq!(
            resolve_restore_token(Some("abc".into())).as_deref(),
            Some("abc")
        );
        assert_eq!(resolve_restore_token(Some("  ".into())), None);
        assert_eq!(resolve_restore_token(None), None);
        assert_eq!(
            expected_request_path("1_42", "qs_start_1"),
            "/org/freedesktop/portal/desktop/request/1_42/qs_start_1"
        );
    }
}
