use std::collections::HashMap;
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
const DBUS_CLOSE_TIMEOUT: Duration = Duration::from_millis(1500);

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
        Some((w, h)) if w > 0 && h > 0 => (u32::try_from(w).ok(), u32::try_from(h).ok()),
        Some(_) | None => (None, None),
    }
}

pub fn resolve_restore_token(new_token: Option<String>) -> Option<String> {
    // If Start completes without returning a new token, clear any stale token.
    new_token.filter(|t| !t.trim().is_empty())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RaceOutcome<T> {
    Ready(T),
    Cancelled,
    TimedOut,
}

async fn wait_for_cancel(cancel_rx: &mut tokio::sync::watch::Receiver<bool>) {
    loop {
        if *cancel_rx.borrow() {
            break;
        }
        if cancel_rx.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

async fn race_cancel<T, F>(
    cancel_rx: &mut tokio::sync::watch::Receiver<bool>,
    timeout: Option<Duration>,
    fut: F,
) -> RaceOutcome<T>
where
    F: std::future::Future<Output = T>,
{
    if *cancel_rx.borrow() {
        return RaceOutcome::Cancelled;
    }
    tokio::select! {
        _ = wait_for_cancel(cancel_rx) => RaceOutcome::Cancelled,
        res = async {
            match timeout {
                Some(t) => tokio::time::timeout(t, fut).await.ok(),
                None => Some(fut.await),
            }
        } => match res {
            Some(v) => RaceOutcome::Ready(v),
            None => RaceOutcome::TimedOut,
        }
    }
}
async fn call_portal_request(
    conn: &Connection,
    method: &str,
    handle_token: &str,
    body: &(impl serde::Serialize + zbus::zvariant::DynamicType),
    timeout: Option<Duration>,
    cancel_rx: &mut tokio::sync::watch::Receiver<bool>,
) -> Result<HashMap<String, OwnedVariant>> {
    if *cancel_rx.borrow() {
        return Err(anyhow!("portal {method} cancelled"));
    }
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
    let reply = match race_cancel(cancel_rx, Some(DBUS_CALL_TIMEOUT), call_fut).await {
        RaceOutcome::Ready(Ok(r)) => r,
        RaceOutcome::Ready(Err(e)) => {
            return Err(e).with_context(|| format!("portal {method} call failed"));
        }
        RaceOutcome::TimedOut => {
            return Err(anyhow!("portal {method} D-Bus call timed out"));
        }
        RaceOutcome::Cancelled => {
            close_request_path(conn, &req_path).await;
            return Err(anyhow!("portal {method} cancelled"));
        }
    };

    let returned_path: OwnedObjectPath = reply.body().deserialize()?;
    if returned_path.as_str() != req_path {
        close_request_path(conn, returned_path.as_str()).await;
        return Err(anyhow!(
            "portal {method} returned unexpected request path {} (expected {})",
            returned_path.as_str(),
            req_path
        ));
    }

    let msg = match race_cancel(cancel_rx, timeout, stream.next()).await {
        RaceOutcome::Cancelled => {
            close_request_path(conn, &req_path).await;
            return Err(anyhow!("portal {method} cancelled"));
        }
        RaceOutcome::TimedOut => {
            close_request_path(conn, &req_path).await;
            return Err(anyhow!("portal {method} Response timed out"));
        }
        RaceOutcome::Ready(Some(Ok(m))) => m,
        RaceOutcome::Ready(Some(Err(e))) => {
            close_request_path(conn, &req_path).await;
            return Err(e).with_context(|| format!("portal Response error for {method}"));
        }
        RaceOutcome::Ready(None) => {
            close_request_path(conn, &req_path).await;
            return Err(anyhow!(
                "portal Response stream ended unexpectedly for {method}"
            ));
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
    initial_pw_fd: Option<OwnedFd>,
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
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                let conn = self.conn.clone();
                let session_path = self.session_path.clone();
                handle.spawn(async move {
                    close_session_path(&conn, &session_path).await;
                });
            }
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
            initial_pw_fd: Some(pw_fd),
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

        // 4. OpenPipeWireRemote (cancellable)
        if *cancel_rx.borrow() {
            return Err(anyhow!("portal OpenPipeWireRemote cancelled"));
        }
        let pw_fd = match race_cancel(
            cancel_rx,
            Some(DBUS_CALL_TIMEOUT),
            open_pipewire_remote_fd(conn, session_path),
        )
        .await
        {
            RaceOutcome::Ready(Ok(fd)) => fd,
            RaceOutcome::Ready(Err(err)) => return Err(err),
            RaceOutcome::TimedOut => return Err(anyhow!("OpenPipeWireRemote timed out")),
            RaceOutcome::Cancelled => return Err(anyhow!("portal OpenPipeWireRemote cancelled")),
        };

        Ok((node_id, width, height, new_restore_token, pw_fd))
    }

    /// Acquire a single-use PipeWire remote fd for a video pipeline.
    /// The initial fd obtained during `start()` is moved out on the first call;
    /// subsequent pipeline rebuilds request a fresh fd via `OpenPipeWireRemote`
    /// so two `pipewiresrc` instances never share/corrupt a `dup()`'d socket.
    pub async fn acquire_pw_fd(&mut self) -> Result<OwnedFd> {
        let conn = &self.conn;
        let session_path = &self.session_path;
        acquire_pw_fd_with(&mut self.initial_pw_fd, || {
            open_pipewire_remote_fd(conn, session_path)
        })
        .await
    }

    pub async fn close(mut self) {
        self.stopped = true;
        self.closed_task.abort();
        close_session_path(&self.conn, &self.session_path).await;
    }
}

async fn open_pipewire_remote_fd(
    conn: &Connection,
    session_path: &OwnedObjectPath,
) -> Result<OwnedFd> {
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
    Ok(z_fd.into())
}

async fn acquire_pw_fd_with<F, Fut>(initial: &mut Option<OwnedFd>, open_fresh: F) -> Result<OwnedFd>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<OwnedFd>>,
{
    if let Some(fd) = initial.take() {
        return Ok(fd);
    }
    open_fresh().await
}

#[cfg(test)]
mod tests;
