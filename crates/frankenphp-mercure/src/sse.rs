//! Server-Sent Events serialization and the response body of the hub.

use std::collections::VecDeque;
use std::convert::Infallible;
use std::fmt::Write;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use http_body::{Body, Frame, SizeHint};
use tokio::sync::mpsc;
use tokio::time::{Instant, Interval, Sleep};

/// Keep-alive comment line.
pub const HEARTBEAT: &[u8] = b":\n";

/// Serializes an event in the `text/event-stream` format.
///
/// `data` is split on CR, LF and CRLF into one `data:` field per line; an
/// empty `data` still produces a `data:` field so the event is dispatched.
pub fn format_event(id: &str, event_type: &str, retry: u64, data: &str) -> String {
    let mut out = String::with_capacity(data.len() + id.len() + 32);
    if !event_type.is_empty() {
        let _ = writeln!(out, "event: {event_type}");
    }
    if retry != 0 {
        let _ = writeln!(out, "retry: {retry}");
    }
    for line in split_lines(data) {
        let _ = writeln!(out, "data: {line}");
    }
    if !id.is_empty() {
        let _ = writeln!(out, "id: {id}");
    }
    out.push('\n');
    out
}

fn split_lines(data: &str) -> impl Iterator<Item = &str> {
    let mut rest = Some(data);
    std::iter::from_fn(move || {
        let current = rest?;
        match current.find(['\r', '\n']) {
            Some(i) => {
                let skip = if current[i..].starts_with("\r\n") {
                    2
                } else {
                    1
                };
                rest = Some(&current[i + skip..]);
                Some(&current[..i])
            }
            None => {
                rest = None;
                Some(current)
            }
        }
    })
}

/// Response body of the hub: a fixed payload or an event stream.
pub struct MercureBody {
    inner: Inner,
}

enum Inner {
    Full(Option<Bytes>),
    Stream(Box<EventStream>),
}

pub(crate) struct EventStream {
    pending: VecDeque<Bytes>,
    receiver: mpsc::Receiver<Bytes>,
    heartbeat: Option<Interval>,
    deadline: Option<Pin<Box<Sleep>>>,
    // Unregisters the subscriber from the hub when the body is dropped.
    _guard: Box<dyn Send + Sync>,
}

impl MercureBody {
    pub fn empty() -> Self {
        Self {
            inner: Inner::Full(None),
        }
    }

    pub fn full(data: impl Into<Bytes>) -> Self {
        let data = data.into();
        Self {
            inner: Inner::Full((!data.is_empty()).then_some(data)),
        }
    }

    pub(crate) fn stream(
        pending: VecDeque<Bytes>,
        receiver: mpsc::Receiver<Bytes>,
        heartbeat: Option<Duration>,
        deadline: Option<Instant>,
        guard: Box<dyn Send + Sync>,
    ) -> Self {
        let heartbeat = heartbeat.map(|period| {
            let mut interval = tokio::time::interval_at(Instant::now() + period, period);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            interval
        });
        Self {
            inner: Inner::Stream(Box::new(EventStream {
                pending,
                receiver,
                heartbeat,
                deadline: deadline.map(|d| Box::pin(tokio::time::sleep_until(d))),
                _guard: guard,
            })),
        }
    }
}

impl Body for MercureBody {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        let stream = match &mut self.get_mut().inner {
            Inner::Full(data) => return Poll::Ready(data.take().map(|d| Ok(Frame::data(d)))),
            Inner::Stream(stream) => stream,
        };

        if let Some(deadline) = &mut stream.deadline
            && deadline.as_mut().poll(cx).is_ready()
        {
            return Poll::Ready(None);
        }
        if let Some(event) = stream.pending.pop_front() {
            return Poll::Ready(Some(Ok(Frame::data(event))));
        }
        match stream.receiver.poll_recv(cx) {
            Poll::Ready(Some(event)) => {
                if let Some(heartbeat) = &mut stream.heartbeat {
                    heartbeat.reset();
                }
                return Poll::Ready(Some(Ok(Frame::data(event))));
            }
            // The hub dropped the subscriber (slow consumer or shutdown).
            Poll::Ready(None) => return Poll::Ready(None),
            Poll::Pending => {}
        }
        if let Some(heartbeat) = &mut stream.heartbeat
            && heartbeat.poll_tick(cx).is_ready()
        {
            return Poll::Ready(Some(Ok(Frame::data(Bytes::from_static(HEARTBEAT)))));
        }
        Poll::Pending
    }

    fn is_end_stream(&self) -> bool {
        matches!(self.inner, Inner::Full(None))
    }

    fn size_hint(&self) -> SizeHint {
        match &self.inner {
            Inner::Full(None) => SizeHint::with_exact(0),
            Inner::Full(Some(data)) => SizeHint::with_exact(data.len() as u64),
            Inner::Stream(_) => SizeHint::default(),
        }
    }
}

impl std::fmt::Debug for MercureBody {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.inner {
            Inner::Full(data) => f.debug_tuple("MercureBody::Full").field(data).finish(),
            Inner::Stream(_) => f.write_str("MercureBody::Stream"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_full_event() {
        assert_eq!(
            format_event("urn:uuid:1", "update", 1500, "hello"),
            "event: update\nretry: 1500\ndata: hello\nid: urn:uuid:1\n\n"
        );
    }

    #[test]
    fn formats_minimal_event() {
        assert_eq!(format_event("1", "", 0, ""), "data: \nid: 1\n\n");
    }

    #[test]
    fn splits_data_lines() {
        assert_eq!(
            format_event("1", "", 0, "a\nb\r\nc\rd\n"),
            "data: a\ndata: b\ndata: c\ndata: d\ndata: \nid: 1\n\n"
        );
        assert_eq!(
            format_event("1", "", 0, "\n\nid: forged"),
            "data: \ndata: \ndata: id: forged\nid: 1\n\n"
        );
    }

    #[tokio::test]
    async fn stream_sends_pending_events_heartbeats_and_ends_with_sender() {
        use http_body_util::BodyExt;

        let (tx, rx) = mpsc::channel(4);
        let mut body = MercureBody::stream(
            VecDeque::from([Bytes::from_static(b"first\n\n")]),
            rx,
            Some(Duration::from_millis(20)),
            None,
            Box::new(()),
        );
        let frame = body.frame().await.unwrap().unwrap().into_data().unwrap();
        assert_eq!(frame, "first\n\n");
        let frame = body.frame().await.unwrap().unwrap().into_data().unwrap();
        assert_eq!(frame, HEARTBEAT);
        tx.send(Bytes::from_static(b"live\n\n")).await.unwrap();
        let frame = body.frame().await.unwrap().unwrap().into_data().unwrap();
        assert_eq!(frame, "live\n\n");
        drop(tx);
        assert!(body.frame().await.is_none());
    }

    #[tokio::test]
    async fn stream_ends_at_deadline() {
        use http_body_util::BodyExt;

        let (_tx, rx) = mpsc::channel(4);
        let mut body = MercureBody::stream(
            VecDeque::new(),
            rx,
            None,
            Some(Instant::now() + Duration::from_millis(10)),
            Box::new(()),
        );
        assert!(body.frame().await.is_none());
    }
}
