//! Cast adapter. Third-party types stay private; Werp owns the media session.
use std::{future::Future, net::SocketAddr, time::Duration};

use oxicast::{
    CastClient, CastEvent,
    types::{IdleReason, MediaStatus, PlayerState},
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{CancellationToken, WerpError};

const RECEIVER: &str = "urn:x-cast:com.google.cast.receiver";
const MEDIA: &str = "urn:x-cast:com.google.cast.media";
const CONNECTION: &str = "urn:x-cast:com.google.cast.tp.connection";
const DEFAULT_RECEIVER: &str = "CC1AD845";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlaybackSnapshot {
    pub media_session_id: i64,
    pub player_state: String,
    #[serde(default)]
    pub current_time: f64,
    pub idle_reason: Option<String>,
    #[serde(default)]
    pub active_track_ids: Vec<i64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Application {
    app_id: String,
    session_id: String,
    transport_id: String,
}

pub struct CastSession {
    client: CastClient,
    app: Option<Application>,
    media_id: Option<i64>,
    content_id: Option<String>,
    loaded_metadata: Option<(String, String)>,
}

async fn bounded<T>(
    cancel: &CancellationToken,
    timeout: Duration,
    name: &str,
    operation: impl Future<Output = Result<T, oxicast::Error>>,
) -> Result<T, WerpError> {
    let result = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(WerpError::Cancelled),
        result = tokio::time::timeout(timeout, operation) => result,
    };
    match result {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(oxicast::Error::Timeout(_))) | Err(_) => Err(WerpError::Cast(format!(
            "{name} timed out after {timeout:?}"
        ))),
        Ok(Err(error)) => Err(cast_error(error)),
    }
}

impl CastSession {
    pub async fn connect(
        address: SocketAddr,
        cancel: &CancellationToken,
    ) -> Result<Self, WerpError> {
        // oxicast's tokio-rustls dependency enables aws-lc as well as ring.
        // Select a default only if the embedding application has not done so.
        if rustls::crypto::CryptoProvider::get_default().is_none() {
            let _ = rustls::crypto::ring::default_provider().install_default();
        }
        let builder = CastClient::builder(address.ip().to_string(), address.port())
            .auto_reconnect(false)
            .request_timeout(REQUEST_TIMEOUT)
            .heartbeat_timeout(REQUEST_TIMEOUT)
            .verify_tls(false);
        let client = bounded(
            cancel,
            REQUEST_TIMEOUT,
            "Receiver connection",
            builder.connect(),
        )
        .await?;
        Ok(Self {
            client,
            app: None,
            media_id: None,
            content_id: None,
            loaded_metadata: None,
        })
    }

    async fn request(
        &self,
        namespace: &str,
        destination: &str,
        payload: Value,
        cancel: &CancellationToken,
    ) -> Result<Value, WerpError> {
        let channel = if namespace == RECEIVER {
            "Receiver"
        } else {
            "Media"
        };
        let name = format!(
            "{channel} {}",
            payload["type"].as_str().unwrap_or("request")
        );
        let response = bounded(cancel, REQUEST_TIMEOUT, &name, async {
            if !self.client.is_connected() {
                return Err(oxicast::Error::Disconnected);
            }
            self.client.send_raw(namespace, destination, payload).await
        })
        .await?;
        check_response(&response)?;
        Ok(response)
    }

    pub async fn launch(&mut self, cancel: &CancellationToken) -> Result<(), WerpError> {
        // Use raw launch so oxicast never adopts a mutable "current application".
        // Its disconnect() then only shuts down transport; STOP is owned below.
        let response = self
            .request(
                RECEIVER,
                "receiver-0",
                json!({"type":"LAUNCH", "appId":DEFAULT_RECEIVER}),
                cancel,
            )
            .await?;
        let mut response = response;
        for _ in 0..15 {
            if let Some(apps) = response
                .pointer("/status/applications")
                .and_then(Value::as_array)
            {
                for value in apps {
                    let app: Application = serde_json::from_value(value.clone())
                        .map_err(|e| WerpError::Cast(e.to_string()))?;
                    if app.app_id == DEFAULT_RECEIVER {
                        bounded(
                            cancel,
                            REQUEST_TIMEOUT,
                            "Receiver app connection",
                            self.client.send_raw_no_reply(
                                CONNECTION,
                                &app.transport_id,
                                json!({"type":"CONNECT", "origin":{}}),
                            ),
                        )
                        .await?;
                        self.app = Some(app);
                        return Ok(());
                    }
                }
            }
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(WerpError::Cancelled),
                _ = tokio::time::sleep(Duration::from_millis(500)) => {}
            }
            response = self
                .request(RECEIVER, "receiver-0", json!({"type":"GET_STATUS"}), cancel)
                .await?;
        }
        Err(WerpError::Cast(
            "Default Media Receiver did not launch".into(),
        ))
    }

    pub async fn load(
        &mut self,
        video: &str,
        content_type: &str,
        subtitles: Option<&str>,
        title: &str,
        start_position: f64,
        cancel: &CancellationToken,
    ) -> Result<Option<PlaybackSnapshot>, WerpError> {
        let app = self
            .app
            .as_ref()
            .ok_or_else(|| WerpError::Cast("receiver has not launched".into()))?;
        // Remember content before LOAD: cancellation may race with its reply.
        self.content_id = Some(video.into());
        self.loaded_metadata = Some((content_type.into(), title.into()));
        self.media_id = None;
        let response = self
            .request(
                MEDIA,
                &app.transport_id,
                load_payload(
                    &app.session_id,
                    video,
                    content_type,
                    subtitles,
                    title,
                    start_position,
                ),
                cancel,
            )
            .await?;
        self.adopt_status(&response)
    }

    /// Reload the same owned video with fresh text-track URLs and playback state.
    pub async fn reload_subtitles(
        &mut self,
        subtitles: Option<&str>,
        position: f64,
        autoplay: bool,
        cancel: &CancellationToken,
    ) -> Result<Option<PlaybackSnapshot>, WerpError> {
        let app = self
            .app
            .as_ref()
            .ok_or_else(|| WerpError::Cast("receiver has not launched".into()))?;
        if self.media_id.is_none() {
            return Err(WerpError::Cast("no owned media session".into()));
        }
        let video = self.content_id.as_ref().unwrap();
        let (content_type, title) = self.loaded_metadata.as_ref().unwrap();
        let mut payload = load_payload(
            &app.session_id,
            video,
            content_type,
            subtitles,
            title,
            position,
        );
        payload["autoplay"] = json!(autoplay);
        self.media_id = None;
        let response = self
            .request(MEDIA, &app.transport_id, payload, cancel)
            .await?;
        self.adopt_status(&response)
    }

    pub async fn status(
        &mut self,
        cancel: &CancellationToken,
    ) -> Result<Option<PlaybackSnapshot>, WerpError> {
        self.wait_for_status(Duration::ZERO, cancel).await
    }

    /// Keep a startup retry on the same receiver app and leave other playback alone.
    pub(crate) async fn check_idle_for_retry(
        &self,
        cancel: &CancellationToken,
    ) -> Result<(), WerpError> {
        let app = self
            .app
            .as_ref()
            .ok_or_else(|| WerpError::Cast("receiver has not launched".into()))?;
        if self.receiver_app_ended(cancel).await? {
            return Err(WerpError::Cast(
                "receiver app changed before audio retry".into(),
            ));
        }
        let response = self
            .request(
                MEDIA,
                &app.transport_id,
                json!({"type":"GET_STATUS"}),
                cancel,
            )
            .await?;
        let idle = response["status"].as_array().is_some_and(|statuses| {
            statuses
                .iter()
                .all(|status| status["playerState"] == "IDLE")
        });
        if !idle {
            return Err(WerpError::Cast(
                "receiver is no longer idle for audio retry".into(),
            ));
        }
        Ok(())
    }

    /// Consume terminal broadcasts while waiting for the next poll and its reply.
    /// A receiver may broadcast FINISHED only once, then return an empty status.
    pub async fn wait_for_status(
        &mut self,
        poll_delay: Duration,
        cancel: &CancellationToken,
    ) -> Result<Option<PlaybackSnapshot>, WerpError> {
        let app = self
            .app
            .as_ref()
            .ok_or_else(|| WerpError::Cast("receiver has not launched".into()))?;
        let value = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(WerpError::Cancelled),
            terminal = self.terminal_event() => return terminal.map(Some),
            value = async {
                tokio::time::sleep(poll_delay).await;
                self.request(
                MEDIA,
                &app.transport_id,
                json!({"type":"GET_STATUS"}),
                cancel,
                ).await
            } => value,
        };
        match value {
            Ok(value) => {
                let status = self.adopt_status(&value)?;
                // A receiver can keep returning stale BUFFERING or empty media
                // status after its app exits, without a CLOSE event. Confirm app
                // ownership outside the select so a media reply cannot cancel
                // this check after we have consumed the triggering event.
                let inactive = status.as_ref().is_none_or(|s| {
                    s.player_state == "BUFFERING"
                        || (s.player_state == "IDLE" && s.idle_reason.is_none())
                });
                if inactive && self.media_id.is_some() && self.receiver_app_ended(cancel).await? {
                    return Ok(Some(self.receiver_stopped_snapshot()));
                }
                Ok(status)
            }
            Err(error) => {
                // An app can disappear without a usable media terminal broadcast.
                // Ask the receiver itself; never turn a network timeout alone into success.
                if cancel.is_cancelled() {
                    return Err(WerpError::Cancelled);
                }
                if self.media_id.is_some() {
                    let ended = self.receiver_app_ended(cancel).await.unwrap_or(false);
                    if cancel.is_cancelled() {
                        return Err(WerpError::Cancelled);
                    }
                    if ended {
                        return Ok(Some(self.receiver_stopped_snapshot()));
                    }
                }
                Err(error)
            }
        }
    }

    async fn receiver_app_ended(&self, cancel: &CancellationToken) -> Result<bool, WerpError> {
        let Some(app) = &self.app else {
            return Ok(false);
        };
        let response = self
            .request(RECEIVER, "receiver-0", json!({"type":"GET_STATUS"}), cancel)
            .await?;
        let status = response
            .get("status")
            .and_then(Value::as_object)
            .ok_or_else(|| WerpError::Cast("receiver omitted its status object".into()))?;
        // Receivers may omit applications entirely when none are running.
        let Some(applications) = status.get("applications") else {
            let ended = status.contains_key("volume");
            tracing::debug!(ended, "receiver status has no application list");
            return Ok(ended);
        };
        let applications = applications
            .as_array()
            .ok_or_else(|| WerpError::Cast("receiver applications field is not an array".into()))?;
        for value in applications {
            let candidate: Application = serde_json::from_value(value.clone())
                .map_err(|e| WerpError::Cast(format!("invalid receiver application: {e}")))?;
            if candidate.app_id == app.app_id
                && candidate.session_id == app.session_id
                && candidate.transport_id == app.transport_id
            {
                tracing::debug!("owned receiver application is still running");
                return Ok(false);
            }
        }
        tracing::debug!(
            applications = applications.len(),
            "owned receiver application is no longer running"
        );
        Ok(true)
    }

    fn receiver_stopped_snapshot(&self) -> PlaybackSnapshot {
        PlaybackSnapshot {
            media_session_id: self
                .media_id
                .expect("only check app termination after adopting media"),
            player_state: "IDLE".into(),
            current_time: 0.0,
            // Internal adapter outcome, distinct from the protocol's FINISHED reason.
            idle_reason: Some("RECEIVER_STOPPED".into()),
            active_track_ids: vec![],
        }
    }

    async fn terminal_event(&self) -> Result<PlaybackSnapshot, WerpError> {
        loop {
            match self.client.next_event().await {
                Some(CastEvent::MediaStatusChanged(status)) => {
                    tracing::debug!(state = ?status.player_state, reason = ?status.idle_reason,
                        position = status.current_time, session = status.media_session_id,
                        "received media status event");
                    if let Some(content) = &self.content_id
                        && let Some(terminal) = owned_terminal(&status, content, self.media_id)
                    {
                        tracing::debug!(state = %terminal.player_state, reason = ?terminal.idle_reason, "received owned terminal media event");
                        return Ok(terminal);
                    }
                }
                Some(CastEvent::RawMessage {
                    namespace,
                    source,
                    payload,
                    ..
                }) if namespace == CONNECTION
                    && self.media_id.is_some()
                    && self
                        .app
                        .as_ref()
                        .is_some_and(|app| app.transport_id == source)
                    && serde_json::from_str::<Value>(&payload)
                        .ok()
                        .is_some_and(|value| value["type"] == "CLOSE") =>
                {
                    let token = CancellationToken::new();
                    if self.receiver_app_ended(&token).await? {
                        return Ok(self.receiver_stopped_snapshot());
                    }
                    return Err(WerpError::Cast(
                        "receiver closed the app channel while the application is still running"
                            .into(),
                    ));
                }
                // MediaSessionEnded lacks content identity. Use the accompanying
                // MediaStatusChanged event, which permits the full ownership check.
                Some(CastEvent::Disconnected(_)) | None => {
                    return Err(WerpError::Cast(
                        "receiver disconnected; playback was not restarted".into(),
                    ));
                }
                _ => {}
            }
        }
    }

    fn adopt_status(&mut self, response: &Value) -> Result<Option<PlaybackSnapshot>, WerpError> {
        let statuses = response
            .get("status")
            .and_then(Value::as_array)
            .ok_or_else(|| WerpError::Cast("receiver omitted the media status array".into()))?;
        for value in statuses {
            let id = value
                .get("mediaSessionId")
                .and_then(Value::as_i64)
                .filter(|id| *id > 0);
            if let Some(content) = &self.content_id
                && id.is_some()
                && owns_status(value, content, self.media_id)
            {
                let status: PlaybackSnapshot = serde_json::from_value(value.clone())
                    .map_err(|e| WerpError::Cast(e.to_string()))?;
                tracing::debug!(state = %status.player_state, reason = ?status.idle_reason,
                    position = status.current_time, session = status.media_session_id,
                    "received owned media status response");
                self.media_id = id;
                return Ok(Some(status));
            }
        }
        if self.media_id.is_some()
            && statuses.iter().any(|s| {
                s.get("mediaSessionId")
                    .and_then(Value::as_i64)
                    .is_some_and(|id| id > 0)
            })
        {
            return Err(WerpError::Cast(
                "media session replaced by another sender".into(),
            ));
        }
        // Empty status and session-zero IDLE are transitional, not completion.
        tracing::debug!(
            entries = statuses.len(),
            "no owned media status in response"
        );
        Ok(None)
    }

    pub async fn command(
        &self,
        kind: &str,
        extra: Value,
        cancel: &CancellationToken,
    ) -> Result<PlaybackSnapshot, WerpError> {
        let app = self
            .app
            .as_ref()
            .ok_or_else(|| WerpError::Cast("receiver has not launched".into()))?;
        let id = self
            .media_id
            .ok_or_else(|| WerpError::Cast("no owned media session".into()))?;
        if !extra.is_object() || !matches!(kind, "PAUSE" | "PLAY" | "SEEK" | "EDIT_TRACKS_INFO") {
            return Err(WerpError::Cast("invalid prototype playback command".into()));
        }
        let mut payload = extra;
        payload["type"] = json!(kind);
        payload["mediaSessionId"] = json!(id);
        let response = self
            .request(MEDIA, &app.transport_id, payload, cancel)
            .await?;
        let status = snapshot(&response)?;
        let value = &response["status"][0];
        if status.media_session_id != id
            || !self
                .content_id
                .as_ref()
                .is_some_and(|content| owns_status(value, content, Some(id)))
        {
            return Err(WerpError::Cast("media session changed".into()));
        }
        Ok(status)
    }

    pub fn is_connected(&self) -> bool {
        self.client.is_connected()
    }

    /// Bounded best-effort remote STOP, followed by deterministic local shutdown.
    /// Uses our URL and session ID, never oxicast's mutable current-session ID.
    pub async fn close(self) -> Result<(), WerpError> {
        self.finish(true).await
    }

    /// Skip remote STOP after confirmed natural completion; still join transport.
    pub async fn finish(self, stop_owned: bool) -> Result<(), WerpError> {
        let stop = async {
            if stop_owned && let (Some(app), Some(content)) = (&self.app, &self.content_id) {
                let token = CancellationToken::new();
                let response = self
                    .request(
                        MEDIA,
                        &app.transport_id,
                        json!({"type":"GET_STATUS"}),
                        &token,
                    )
                    .await?;
                if let Some(status) = response
                    .get("status")
                    .and_then(Value::as_array)
                    .and_then(|a| a.first())
                    && owns_status(status, content, self.media_id)
                    && status.get("playerState").and_then(Value::as_str) != Some("IDLE")
                    && let Some(id) = status
                        .get("mediaSessionId")
                        .and_then(Value::as_i64)
                        .filter(|id| *id > 0)
                {
                    self.request(
                        MEDIA,
                        &app.transport_id,
                        json!({"type":"STOP", "mediaSessionId":id}),
                        &token,
                    )
                    .await?;
                }
            }
            Ok::<_, WerpError>(())
        };
        let remote = tokio::time::timeout(Duration::from_secs(2), stop).await;
        // Always run this even when remote STOP fails or times out.
        self.client.disconnect().await.map_err(cast_error)?;
        match remote {
            Ok(result) => result,
            Err(_) => Err(WerpError::Cast(
                "remote STOP timed out; local connection closed".into(),
            )),
        }
    }
}

fn cast_error(error: oxicast::Error) -> WerpError {
    WerpError::Cast(error.to_string())
}

fn check_response(response: &Value) -> Result<(), WerpError> {
    match response.get("type").and_then(Value::as_str) {
        Some("MEDIA_STATUS" | "RECEIVER_STATUS") => Ok(()),
        Some("INVALID_REQUEST") if response["reason"] == "INVALID_MEDIA_SESSION_ID" => {
            Err(WerpError::CastMediaSessionMissing(response.clone()))
        }
        _ => Err(WerpError::Cast(format!("receiver response: {response}"))),
    }
}

fn snapshot(response: &Value) -> Result<PlaybackSnapshot, WerpError> {
    let value = response
        .get("status")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .ok_or_else(|| WerpError::Cast(format!("no media status: {response}")))?;
    serde_json::from_value(value.clone()).map_err(|e| WerpError::Cast(e.to_string()))
}

fn owns_status(status: &Value, content: &str, id: Option<i64>) -> bool {
    let reported_content = status.pointer("/media/contentId").and_then(Value::as_str);
    let same_id =
        id.is_some_and(|id| status.get("mediaSessionId").and_then(Value::as_i64) == Some(id));
    (reported_content == Some(content) && id.is_none_or(|_| same_id))
        || (reported_content.is_none() && same_id)
}

fn owned_terminal(
    status: &MediaStatus,
    content: &str,
    id: Option<i64>,
) -> Option<PlaybackSnapshot> {
    let reported_id = i64::from(status.media_session_id);
    if reported_id <= 0 || status.player_state != PlayerState::Idle {
        return None;
    }
    let reason = match status.idle_reason? {
        IdleReason::Finished => "FINISHED",
        IdleReason::Cancelled => "CANCELLED",
        IdleReason::Interrupted => "INTERRUPTED",
        IdleReason::Error => "ERROR",
        _ => return None,
    };
    let mut identity = json!({"mediaSessionId":reported_id});
    if let Some(media) = &status.media {
        identity["media"] = json!({"contentId":media.content_id});
    }
    if !owns_status(&identity, content, id) {
        return None;
    }
    Some(PlaybackSnapshot {
        media_session_id: reported_id,
        player_state: "IDLE".into(),
        current_time: status.current_time,
        idle_reason: Some(reason.into()),
        // oxicast's typed events omit tracks. Confirmation comes from the raw
        // LOAD/EDIT/status replies, not an invented track state at completion.
        active_track_ids: vec![],
    })
}

fn load_payload(
    session: &str,
    video: &str,
    content_type: &str,
    subtitles: Option<&str>,
    title: &str,
    start_position: f64,
) -> Value {
    let mut payload = json!({
        "type":"LOAD", "sessionId":session, "autoplay":true, "currentTime":start_position,
        "media":{
            "contentId":video, "contentType":content_type, "streamType":"BUFFERED",
            "metadata":{"metadataType":0,"title":title}
        }
    });
    if let Some(subtitles) = subtitles {
        payload["media"]["textTrackStyle"] = json!({
            "foregroundColor":"#FFFFFFFF", "backgroundColor":"#00000000",
            "edgeType":"OUTLINE", "edgeColor":"#000000FF", "windowType":"NONE"
        });
        payload["activeTrackIds"] = json!([1]);
        payload["media"]["tracks"] = json!([{"trackId":1,"type":"TEXT","subtype":"SUBTITLES",
                "trackContentId":subtitles,"trackContentType":"text/vtt",
                "name":"Subtitles"}]);
    }
    payload
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn text_subtitles_use_outlined_glyphs_without_background_boxes() {
        let payload = load_payload(
            "session",
            "video",
            "video/mp4",
            Some("captions"),
            "title",
            0.0,
        );
        let style = &payload["media"]["textTrackStyle"];
        assert_eq!(style["backgroundColor"], "#00000000");
        assert_eq!(style["edgeType"], "OUTLINE");
        assert_eq!(style["edgeColor"], "#000000FF");
        assert_eq!(style["foregroundColor"], "#FFFFFFFF");
        assert_eq!(style["windowType"], "NONE");
        assert!(
            load_payload("session", "video", "video/mp4", None, "title", 0.0)["media"]
                .get("textTrackStyle")
                .is_none()
        );
    }
    #[test]
    fn rejects_load_errors_and_does_not_own_another_senders_media() {
        assert!(check_response(&json!({"type":"LOAD_FAILED","detailedErrorCode":104})).is_err());
        let ours = json!({"mediaSessionId":7,"media":{"contentId":"ours"}});
        assert!(owns_status(&ours, "ours", Some(7)));
        assert!(!owns_status(&ours, "ours", Some(8)));
        assert!(!owns_status(&ours, "theirs", Some(7)));
        assert!(snapshot(&json!({"type":"MEDIA_STATUS","status":[]})).is_err());
    }
    #[tokio::test]
    async fn pending_request_is_cancellable_and_bounded() {
        let token = CancellationToken::new();
        let cancel = async {
            tokio::task::yield_now().await;
            token.cancel();
        };
        let (result, ()) = tokio::join!(
            bounded::<()>(
                &token,
                Duration::from_secs(1),
                "Media GET_STATUS",
                std::future::pending()
            ),
            cancel
        );
        assert!(matches!(result, Err(WerpError::Cancelled)));
        let result = bounded::<()>(
            &CancellationToken::new(),
            Duration::from_millis(10),
            "Media GET_STATUS",
            std::future::pending(),
        )
        .await;
        assert!(
            matches!(result, Err(WerpError::Cast(message)) if message == "Media GET_STATUS timed out after 10ms")
        );
    }
}
