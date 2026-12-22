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

        // Wait for response with matching ID
        let timeout = Duration::from_secs(1);
        let response = time::timeout(timeout, async {
            match inner.reader.next().await {
                Some(Ok(resp)) => {
                    if resp.id != expected_id {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!(
                                "Response ID mismatch: expected {}, got {}",
                                expected_id, resp.id
                            ),
                        ));
                    }
                    Ok(resp)
                }
                Some(Err(e)) => Err(e),
                None => Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "Control stream closed",
                )),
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
