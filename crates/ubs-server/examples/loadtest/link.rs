//! A push channel's socket, in its own task so that events keep arriving while
//! a request sent over the same socket waits for its answer
//! (`extension/src/background/push.ts`).

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use ubs_proto::{ClientMessage, Command, PushMessage, RecordChange, TunnelMessage, TunnelRequest};

use crate::report::Stats;

pub type Ws = WebSocketStream<TcpStream>;

/// How long the extension gives a request before it presumes the connection dead.
const ANSWER: Duration = Duration::from_secs(8);

pub enum Event {
    Push(PushMessage),
    Records(Box<RecordChange>),
    Command(Box<Command>),
}

enum Out {
    Text(String),
    Ask(TunnelRequest, oneshot::Sender<(u16, Vec<u8>)>),
    Close,
}

/// The sending side of a channel; the task ends it on [`Link::close`].
#[derive(Clone)]
pub struct Link {
    out: mpsc::UnboundedSender<Out>,
}

/// The bytes of a WebSocket frame: a client masks what it sends.
pub fn frame_len(payload: usize, masked: bool) -> u64 {
    let length_field = match payload {
        0..=125 => 0,
        126..=65535 => 2,
        _ => 8,
    };
    (payload + 2 + length_field + if masked { 4 } else { 0 }) as u64
}

impl Link {
    /// Takes over a socket that is ready. The receiver ends once the
    /// connection is lost.
    pub fn start(ws: Ws, stats: Arc<Stats>) -> (Link, mpsc::UnboundedReceiver<Event>) {
        let (out, commands) = mpsc::unbounded_channel();
        let (events, receiver) = mpsc::unbounded_channel();
        tokio::spawn(run(ws, stats, commands, events));
        (Link { out }, receiver)
    }

    pub fn ping(&self) {
        let ping = serde_json::to_string(&ClientMessage::Ping).expect("serializes");
        let _ = self.out.send(Out::Text(ping));
    }

    pub fn close(&self) {
        let _ = self.out.send(Out::Close);
    }

    /// The status and body of the reply; `None` if the connection was lost
    /// first. A request that goes unanswered closes the connection.
    pub async fn ask(&self, request: TunnelRequest) -> Option<(u16, Vec<u8>)> {
        let (reply, answer) = oneshot::channel();
        // Room for a slow uplink, as the extension allows.
        let wait = ANSWER + Duration::from_millis(request.body.len() as u64 / 10);
        self.out.send(Out::Ask(request, reply)).ok()?;
        match tokio::time::timeout(wait, answer).await {
            Ok(answer) => answer.ok(),
            Err(_) => {
                self.close();
                None
            }
        }
    }
}

/// Returns when the connection is lost or closed, dropping whatever still
/// waits for an answer.
async fn run(
    mut ws: Ws,
    stats: Arc<Stats>,
    mut commands: mpsc::UnboundedReceiver<Out>,
    events: mpsc::UnboundedSender<Event>,
) {
    let mut waiting = HashMap::new();
    let mut next_id = 1u32;
    loop {
        tokio::select! {
            command = commands.recv() => match command {
                Some(Out::Text(text)) => {
                    stats.record_ws_keepalive(frame_len(text.len(), true), 0, 1);
                    if ws.send(Message::text(text)).await.is_err() {
                        return;
                    }
                }
                Some(Out::Ask(mut request, reply)) => {
                    request.id = next_id;
                    next_id = next_id.wrapping_add(1).max(1);
                    let mut frame = Vec::new();
                    ciborium::into_writer(&request, &mut frame).expect("serializes");
                    let frame = ubs_proto::frame::pack(frame);
                    stats.record_ws_data(frame_len(frame.len(), true), 0);
                    waiting.insert(request.id, reply);
                    if ws.send(Message::binary(frame)).await.is_err() {
                        return;
                    }
                }
                Some(Out::Close) | None => {
                    let _ = ws.close(None).await;
                    return;
                }
            },
            message = ws.next() => {
                let Some(Ok(message)) = message else { return };
                if let Some(event) = receive(&stats, &mut waiting, message)
                    && events.send(event).is_err()
                {
                    return;
                }
            }
        }
    }
}

/// Counts a frame from the server, answers the request it replies to, and
/// returns the event it carries, if any.
fn receive(
    stats: &Stats,
    waiting: &mut HashMap<u32, oneshot::Sender<(u16, Vec<u8>)>>,
    message: Message,
) -> Option<Event> {
    match message {
        Message::Text(text) => {
            let bytes = frame_len(text.len(), false);
            // The server's one-way 1-byte keepalive.
            if text.len() <= 1 {
                stats.record_ws_keepalive(0, bytes, 1);
                return None;
            }
            let push = serde_json::from_str::<PushMessage>(&text).ok()?;
            if push == PushMessage::Pong {
                stats.record_ws_keepalive(0, bytes, 1);
                return None;
            }
            stats.record_ws_data(0, bytes);
            Some(Event::Push(push))
        }
        Message::Binary(frame) => {
            stats.record_ws_data(0, frame_len(frame.len(), false));
            let message = ubs_proto::frame::unpack(&frame, usize::MAX)?;
            match ciborium::from_reader(&*message).ok()? {
                TunnelMessage::Records(change) => Some(Event::Records(change)),
                TunnelMessage::Command(command) => Some(Event::Command(command)),
                TunnelMessage::Reply { id, status, body } => {
                    let _ = waiting.remove(&id)?.send((status, body));
                    None
                }
                TunnelMessage::Ready { .. } => None,
            }
        }
        Message::Ping(payload) => {
            // The server's WebSocket ping and our pong.
            let len = payload.len();
            stats.record_ws_keepalive(frame_len(len, true), frame_len(len, false), 2);
            None
        }
        _ => None,
    }
}
