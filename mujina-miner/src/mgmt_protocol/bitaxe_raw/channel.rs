//! Control channel for bitaxe-raw protocol.
//!
//! This module provides a control channel abstraction that handles
//! packet ID management and request/response correlation.

use futures::SinkExt;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::Mutex;
use tokio::time;
use tokio_stream::StreamExt;
use tokio_util::codec::{FramedRead, FramedWrite};

use super::{ControlCodec, Packet, Response, ResponseFormat};
use crate::tracing::prelude::*;

/// Control channel for bitaxe-raw protocol communication.
///
/// This channel handles packet ID allocation and request/response matching.
/// It can be cloned to allow multiple components to share the same channel.
#[derive(Clone)]
pub struct ControlChannel {
    inner: Arc<Mutex<ControlChannelInner>>,
}

struct ControlChannelInner {
    writer: FramedWrite<Pin<Box<dyn AsyncWrite + Send>>, ControlCodec>,
    reader: FramedRead<Pin<Box<dyn AsyncRead + Send>>, ControlCodec>,
    next_id: u8,
}

impl ControlChannel {
    /// Create a new control channel over an async byte stream.
    ///
    /// The `format` parameter selects the response framing and error
    /// signaling variant. See [`ResponseFormat`] for details.
    pub fn new<S>(stream: S, format: ResponseFormat) -> Self
    where
        S: AsyncRead + AsyncWrite + Send + 'static,
    {
        let (reader, writer) = tokio::io::split(stream);
        Self {
            inner: Arc::new(Mutex::new(ControlChannelInner {
                writer: FramedWrite::new(Box::pin(writer), ControlCodec::new(format)),
                reader: FramedRead::new(Box::pin(reader), ControlCodec::new(format)),
                next_id: 0,
            })),
        }
    }

    /// Send a raw packet and wait for response.
    pub async fn send_packet(&self, mut packet: Packet) -> io::Result<Response> {
        let mut inner = self.inner.lock().await;

        // Assign packet ID
        packet.id = inner.next_id;
        inner.next_id = inner.next_id.wrapping_add(1);
        let expected_id = packet.id;

        // Send the packet (logging happens in encoder)
        inner.writer.send(packet).await?;

        // Wait for the response with the matching ID. One with
        // another ID answers an earlier call whose caller timed out
        // or went away before it arrived. Skip it, or each later
        // call would read the response to the call before it.
        let timeout = Duration::from_secs(1);
        let response = time::timeout(timeout, async {
            loop {
                match inner.reader.next().await {
                    Some(Ok(resp)) if resp.id == expected_id => return Ok(resp),
                    Some(Ok(resp)) => debug!(
                        expected = expected_id,
                        got = resp.id,
                        "Skipping a stale control response"
                    ),
                    Some(Err(e)) => return Err(e),
                    None => {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "Control stream closed",
                        ));
                    }
                }
            }
        })
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "Control command timeout"))??;

        // Check for protocol errors
        if let Some(error) = response.error() {
            return Err(io::Error::other(format!(
                "Control protocol error: {:?}",
                error
            )));
        }

        Ok(response)
    }

    /// Send a packet without waiting for a response.
    ///
    /// Used for commands where the remote side will not (or cannot)
    /// reply, such as a reboot that resets the device immediately.
    pub async fn send_packet_no_reply(&self, mut packet: Packet) -> io::Result<()> {
        let mut inner = self.inner.lock().await;

        packet.id = inner.next_id;
        inner.next_id = inner.next_id.wrapping_add(1);

        inner.writer.send(packet).await
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::AsyncWriteExt;

    use super::super::Page;
    use super::*;

    /// Returns a v1 success response with no payload for `id`.
    fn answer(id: u8) -> [u8; 4] {
        [4, 0, id, 0]
    }

    #[tokio::test]
    async fn a_call_skips_the_response_to_a_call_that_gave_up() {
        let (host, mut device) = tokio::io::duplex(1024);
        let channel = ControlChannel::new(host, ResponseFormat::V1);
        let packet = || Packet::new(Page::GPIO, 0, vec![]);

        // The first caller goes away before the device answers.
        let gave_up = time::timeout(Duration::from_millis(50), channel.send_packet(packet())).await;
        assert!(gave_up.is_err(), "the device has not answered yet");

        // The device answers both calls, the first one late.
        let second = tokio::spawn({
            let channel = channel.clone();
            async move { channel.send_packet(packet()).await }
        });
        device.write_all(&answer(0)).await.unwrap();
        device.write_all(&answer(1)).await.unwrap();

        let response = second
            .await
            .unwrap()
            .expect("the second call gets its own response");
        assert_eq!(response.id, 1);
    }
}
