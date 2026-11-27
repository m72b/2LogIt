//! Length-prefixed JSON framing: `u32` little-endian length + payload.

use std::time::Duration;

use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::time::timeout;

use crate::error::{IpcError, Result};

/// Maximum accepted payload size (1 MiB).
pub const MAX_FRAME_LEN: usize = 1024 * 1024;

/// Serialize `msg` into a complete frame (header + payload).
pub fn encode<T: Serialize>(msg: &T) -> Result<Vec<u8>> {
    let payload = serde_json::to_vec(msg)?;
    if payload.len() > MAX_FRAME_LEN {
        return Err(IpcError::FrameTooLarge {
            len: payload.len(),
            max: MAX_FRAME_LEN,
        });
    }
    let mut frame = Vec::with_capacity(4 + payload.len());
    frame.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    frame.extend_from_slice(&payload);
    Ok(frame)
}

/// Validate a frame header and return the payload length.
pub fn decode_header(header: [u8; 4]) -> Result<usize> {
    let len = u32::from_le_bytes(header) as usize;
    if len > MAX_FRAME_LEN {
        return Err(IpcError::FrameTooLarge {
            len,
            max: MAX_FRAME_LEN,
        });
    }
    Ok(len)
}

/// Decode a payload (without header) into a message.
pub fn decode<T: DeserializeOwned>(payload: &[u8]) -> Result<T> {
    Ok(serde_json::from_slice(payload)?)
}

pub async fn write_message<W, T>(writer: &mut W, msg: &T) -> Result<()>
where
    W: AsyncWrite + Unpin,
    T: Serialize,
{
    let mut frame = encode(msg)?;
    let written = write_frame(writer, &frame).await;
    twologit_core::secret::zero_bytes(&mut frame);
    written
}

/// Write an already [`encode`]d frame.
pub async fn write_frame<W>(writer: &mut W, frame: &[u8]) -> Result<()>
where
    W: AsyncWrite + Unpin,
{
    writer.write_all(frame).await?;
    writer.flush().await?;
    Ok(())
}

/// Read one message. Returns `Ok(None)` if the peer closed the connection
/// cleanly between frames. A `Malformed` error leaves the stream positioned at
/// the next frame, so the caller may keep using the connection.
pub async fn read_message<R, T>(reader: &mut R) -> Result<Option<T>>
where
    R: AsyncRead + Unpin,
    T: DeserializeOwned,
{
    let mut header = [0u8; 4];
    if reader.read(&mut header[..1]).await? == 0 {
        return Ok(None);
    }
    let mut payload = read_rest(reader, header).await?;
    let message = decode(&payload).map(Some);
    // Requests may carry a password or token (protocol 6): never leave it
    // in a freed buffer.
    twologit_core::secret::zero_bytes(&mut payload);
    message
}

/// Like [`read_message`], with two deadlines: the first byte of the next
/// frame must arrive within `idle`, and once it has, the rest of the frame
/// within `frame`. Either deadline passing yields [`IpcError::Timeout`]; the
/// stream is then mid-frame or unused and should be closed.
pub async fn read_message_within<R, T>(
    reader: &mut R,
    idle: Duration,
    frame: Duration,
) -> Result<Option<T>>
where
    R: AsyncRead + Unpin,
    T: DeserializeOwned,
{
    let mut header = [0u8; 4];
    let first = timeout(idle, reader.read(&mut header[..1]))
        .await
        .map_err(|_| IpcError::Timeout)?;
    if first? == 0 {
        return Ok(None);
    }
    let payload = timeout(frame, read_rest(reader, header))
        .await
        .map_err(|_| IpcError::Timeout)??;
    decode(&payload).map(Some)
}

/// Read the remaining 3 header bytes (the first is already in `header`) and
/// the payload, validating the length before allocating.
async fn read_rest<R>(reader: &mut R, mut header: [u8; 4]) -> Result<Vec<u8>>
where
    R: AsyncRead + Unpin,
{
    reader.read_exact(&mut header[1..]).await?;
    let len = decode_header(header)?;
    let mut payload = vec![0u8; len];
    reader.read_exact(&mut payload).await?;
    Ok(payload)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::Request;

    #[test]
    fn encode_decode_roundtrip() {
        let frame = encode(&Request::Ping).unwrap();
        let len = decode_header(frame[..4].try_into().unwrap()).unwrap();
        assert_eq!(len, frame.len() - 4);
        assert_eq!(decode::<Request>(&frame[4..]).unwrap(), Request::Ping);
    }

    #[test]
    fn header_is_little_endian() {
        let frame = encode(&Request::Ping).unwrap();
        assert_eq!(&frame[..4], &(frame.len() as u32 - 4).to_le_bytes());
    }

    #[test]
    fn oversize_header_rejected() {
        let too_big = (MAX_FRAME_LEN as u32 + 1).to_le_bytes();
        assert!(matches!(
            decode_header(too_big),
            Err(IpcError::FrameTooLarge { .. })
        ));
        assert_eq!(
            decode_header((MAX_FRAME_LEN as u32).to_le_bytes()).unwrap(),
            MAX_FRAME_LEN
        );
    }

    #[test]
    fn oversize_encode_rejected() {
        let big = Request::Hello {
            protocol_version: 1,
            client: "x".repeat(MAX_FRAME_LEN),
        };
        assert!(matches!(encode(&big), Err(IpcError::FrameTooLarge { .. })));
    }

    #[tokio::test]
    async fn stream_roundtrip_and_eof() {
        let (mut a, mut b) = tokio::io::duplex(1024);
        write_message(&mut a, &Request::GetStatus).await.unwrap();
        write_message(&mut a, &Request::Ping).await.unwrap();
        drop(a);
        assert_eq!(
            read_message::<_, Request>(&mut b).await.unwrap(),
            Some(Request::GetStatus)
        );
        assert_eq!(
            read_message::<_, Request>(&mut b).await.unwrap(),
            Some(Request::Ping)
        );
        assert_eq!(read_message::<_, Request>(&mut b).await.unwrap(), None);
    }

    #[tokio::test]
    async fn oversize_frame_rejected_before_allocation() {
        let (mut a, mut b) = tokio::io::duplex(64);
        a.write_all(&u32::MAX.to_le_bytes()).await.unwrap();
        let err = read_message::<_, Request>(&mut b).await.unwrap_err();
        assert!(matches!(err, IpcError::FrameTooLarge { .. }));
    }

    #[tokio::test]
    async fn truncated_frame_is_io_error() {
        let (mut a, mut b) = tokio::io::duplex(64);
        a.write_all(&10u32.to_le_bytes()).await.unwrap();
        a.write_all(b"{}").await.unwrap();
        drop(a);
        assert!(matches!(
            read_message::<_, Request>(&mut b).await,
            Err(IpcError::Io(_))
        ));
    }

    #[tokio::test]
    async fn idle_and_partial_frame_deadlines() {
        let short = Duration::from_millis(50);
        let long = Duration::from_secs(30);

        // Nothing arrives: idle deadline.
        let (_a, mut b) = tokio::io::duplex(64);
        assert!(matches!(
            read_message_within::<_, Request>(&mut b, short, long).await,
            Err(IpcError::Timeout)
        ));

        // A header starts but the frame never completes: frame deadline.
        let (mut a, mut b) = tokio::io::duplex(64);
        a.write_all(&[5, 0]).await.unwrap();
        assert!(matches!(
            read_message_within::<_, Request>(&mut b, long, short).await,
            Err(IpcError::Timeout)
        ));

        // Complete frames and clean EOF behave like read_message.
        let (mut a, mut b) = tokio::io::duplex(64);
        write_message(&mut a, &Request::Ping).await.unwrap();
        drop(a);
        assert_eq!(
            read_message_within::<_, Request>(&mut b, short, short)
                .await
                .unwrap(),
            Some(Request::Ping)
        );
        assert_eq!(
            read_message_within::<_, Request>(&mut b, short, short)
                .await
                .unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn malformed_json_keeps_stream_usable() {
        let (mut a, mut b) = tokio::io::duplex(256);
        a.write_all(&3u32.to_le_bytes()).await.unwrap();
        a.write_all(b"xyz").await.unwrap();
        write_message(&mut a, &Request::Ping).await.unwrap();
        assert!(matches!(
            read_message::<_, Request>(&mut b).await,
            Err(IpcError::Malformed(_))
        ));
        assert_eq!(
            read_message::<_, Request>(&mut b).await.unwrap(),
            Some(Request::Ping)
        );
    }
}
