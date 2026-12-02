//! Framing shared by both ends of the daemon socket.

use serde::Deserialize;
use serde::Serialize;
use tarpc::serde_transport;
use tarpc::tokio_serde::formats::Bincode;
use tokio::net::UnixStream;
use tokio_util::codec::LengthDelimitedCodec;

/// Largest message either side accepts. File contents travel in one
/// message, so this is also the largest file the protocol can carry.
pub const MAX_FRAME_LEN: usize = 1 << 30;

/// A tarpc transport over a Unix socket: length-delimited bincode frames.
pub type Transport<Item, SinkItem> =
    serde_transport::Transport<UnixStream, Item, SinkItem, Bincode<Item, SinkItem>>;

/// Wraps a connected socket in the transport both ends use.
pub fn wrap<Item, SinkItem>(stream: UnixStream) -> Transport<Item, SinkItem>
where
    Item: for<'de> Deserialize<'de>,
    SinkItem: Serialize,
{
    let framed = LengthDelimitedCodec::builder()
        .max_frame_length(MAX_FRAME_LEN)
        .new_framed(stream);
    serde_transport::new(framed, Bincode::default())
}
