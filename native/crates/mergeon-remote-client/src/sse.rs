//! Streaming Server-Sent Events (SSE) client with automatic ticket renewal and backoff.

use std::io::{BufRead, BufReader};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use mergeon_observe::ObserveConnectionState;
use mergeon_remote_protocol::SseEnvelope;

use crate::client::RemoteHostClient;

const INITIAL_BACKOFF: Duration = Duration::from_millis(250);
const MAX_BACKOFF: Duration = Duration::from_secs(5);

/// Live SSE subscription handle. Dropping this handle signals the background
/// reader to stop delivering events and exit cleanly.
pub struct EventSubscription {
    stop: Arc<AtomicBool>,
}

impl EventSubscription {
    /// Signals the background stream loop to stop immediately.
    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
    }

    /// Returns `true` if cancellation has been requested.
    pub fn is_stopped(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }
}

impl Drop for EventSubscription {
    fn drop(&mut self) {
        self.stop();
    }
}

pub(crate) fn spawn_sse_subscription<FE, FS>(
    client: RemoteHostClient,
    repo_id: String,
    mut on_event: FE,
    mut on_state: FS,
) -> EventSubscription
where
    FE: FnMut(SseEnvelope) + Send + 'static,
    FS: FnMut(ObserveConnectionState) + Send + 'static,
{
    let stop = Arc::new(AtomicBool::new(false));
    let thread_stop = Arc::clone(&stop);

    let _ = thread::Builder::new()
        .name(format!("mergeon-remote-sse-{repo_id}"))
        .spawn(move || {
            let mut attempt: u32 = 0;
            let mut backoff = INITIAL_BACKOFF;

            if !thread_stop.load(Ordering::Acquire) {
                on_state(ObserveConnectionState::Connecting);
            }

            while !thread_stop.load(Ordering::Acquire) {
                let connect_start = Instant::now();
                // Refresh host capabilities/protocol version on every connect and reconnect so
                // upgrading or downgrading `mergeon-watch` is picked up immediately.
                let _ = client.health();
                let ticket = match client.request_stream_ticket(&repo_id) {
                    Ok(t) => t,
                    Err(err) => {
                        if thread_stop.load(Ordering::Acquire) {
                            break;
                        }
                        let msg = err.to_string();
                        if msg.contains("HTTP 401")
                            || msg.contains("automatic session renewal failed")
                        {
                            on_state(ObserveConnectionState::Offline { error: msg });
                            break;
                        }
                        attempt = attempt.saturating_add(1);
                        on_state(ObserveConnectionState::Reconnecting {
                            attempt,
                            error: msg,
                        });
                        sleep_interruptible(&thread_stop, backoff);
                        backoff = (backoff * 2).min(MAX_BACKOFF);
                        continue;
                    }
                };

                let url = match client.events_url(&repo_id, &ticket.ticket) {
                    Ok(url) => url,
                    Err(err) => {
                        on_state(ObserveConnectionState::Offline {
                            error: err.to_string(),
                        });
                        break;
                    }
                };

                let resp = match client
                    .stream_agent()
                    .get(&url)
                    .header("Accept", "text/event-stream")
                    .call()
                {
                    Ok(resp) => resp,
                    Err(err) => {
                        if thread_stop.load(Ordering::Acquire) {
                            break;
                        }
                        attempt = attempt.saturating_add(1);
                        on_state(ObserveConnectionState::Reconnecting {
                            attempt,
                            error: err.to_string(),
                        });
                        sleep_interruptible(&thread_stop, backoff);
                        backoff = (backoff * 2).min(MAX_BACKOFF);
                        continue;
                    }
                };

                let status = resp.status().as_u16();
                if status != 200 {
                    if thread_stop.load(Ordering::Acquire) {
                        break;
                    }
                    let err_msg = format!("SSE stream rejected (HTTP {status})");
                    if status == 401 || status == 403 || status == 404 {
                        on_state(ObserveConnectionState::Offline { error: err_msg });
                        break;
                    }
                    attempt = attempt.saturating_add(1);
                    on_state(ObserveConnectionState::Reconnecting {
                        attempt,
                        error: err_msg,
                    });
                    sleep_interruptible(&thread_stop, backoff);
                    backoff = (backoff * 2).min(MAX_BACKOFF);
                    continue;
                }

                // Connected!
                attempt = 0;
                backoff = INITIAL_BACKOFF;
                let latency_ms = connect_start.elapsed().as_millis().min(u32::MAX as u128) as u32;
                if !thread_stop.load(Ordering::Acquire) {
                    on_state(ObserveConnectionState::Live {
                        latency_ms: Some(latency_ms),
                    });
                }

                let reader = BufReader::new(resp.into_body().into_reader());
                let disconnect_reason = read_sse_stream(reader, &thread_stop, &mut on_event);

                if thread_stop.load(Ordering::Acquire) {
                    break;
                }

                attempt = attempt.saturating_add(1);
                on_state(ObserveConnectionState::Reconnecting {
                    attempt,
                    error: disconnect_reason,
                });
                sleep_interruptible(&thread_stop, backoff);
                backoff = (backoff * 2).min(MAX_BACKOFF);
            }
        });

    EventSubscription { stop }
}

fn read_sse_stream<R, FE>(mut reader: BufReader<R>, stop: &AtomicBool, on_event: &mut FE) -> String
where
    R: std::io::Read,
    FE: FnMut(SseEnvelope),
{
    let mut line = String::new();
    let mut data_lines: Vec<String> = Vec::new();

    loop {
        if stop.load(Ordering::Acquire) {
            return "cancelled".to_string();
        }
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => {
                // Flush trailing frame if server closed cleanly right after data.
                flush_sse_data(&mut data_lines, stop, on_event);
                return "stream closed by remote host".to_string();
            }
            Ok(_) => {
                let trimmed = line.trim_end_matches(['\r', '\n']);
                if trimmed.is_empty() {
                    flush_sse_data(&mut data_lines, stop, on_event);
                    continue;
                }
                if trimmed.starts_with(':') {
                    // Comment / keepalive line.
                    continue;
                }
                if let Some(rest) = trimmed.strip_prefix("data:") {
                    // Per SSE spec, strip a single leading space if present.
                    let payload = rest.strip_prefix(' ').unwrap_or(rest);
                    data_lines.push(payload.to_string());
                }
            }
            Err(err) => {
                return format!("SSE read error: {err}");
            }
        }
    }
}

fn flush_sse_data<FE>(data_lines: &mut Vec<String>, stop: &AtomicBool, on_event: &mut FE)
where
    FE: FnMut(SseEnvelope),
{
    if data_lines.is_empty() || stop.load(Ordering::Acquire) {
        data_lines.clear();
        return;
    }
    let payload = data_lines.join("\n");
    data_lines.clear();

    match serde_json::from_str::<SseEnvelope>(&payload) {
        Ok(envelope) => {
            if !stop.load(Ordering::Acquire) {
                on_event(envelope);
            }
        }
        Err(err) => {
            log::warn!("Ignoring malformed SSE envelope from remote host: {err}");
        }
    }
}

fn sleep_interruptible(stop: &AtomicBool, duration: Duration) {
    let deadline = Instant::now() + duration;
    while !stop.load(Ordering::Acquire) {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let step = (deadline - now).min(Duration::from_millis(50));
        thread::sleep(step);
    }
}
