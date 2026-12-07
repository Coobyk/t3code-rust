//! The socket under a session: text frames in, text frames out.

use std::collections::BTreeMap;
use std::pin::Pin;

use async_trait::async_trait;
use futures::{Sink, SinkExt, Stream, StreamExt};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::{HeaderName, HeaderValue};
use tokio_tungstenite::tungstenite::Message;

pub type FrameSink = Pin<Box<dyn Sink<String, Error = String> + Send>>;
pub type FrameStream = Pin<Box<dyn Stream<Item = Result<String, String>> + Send>>;

/// Opens the websocket for one session. Tests substitute an in-memory pair.
#[async_trait]
pub trait SocketConnector: Send + Sync + 'static {
    async fn open(
        &self,
        url: &str,
        headers: &BTreeMap<String, String>,
    ) -> Result<(FrameSink, FrameStream), String>;
}

/// Connects with tokio-tungstenite.
#[derive(Debug, Default, Clone, Copy)]
pub struct WebSocketConnector;

#[async_trait]
impl SocketConnector for WebSocketConnector {
    async fn open(
        &self,
        url: &str,
        headers: &BTreeMap<String, String>,
    ) -> Result<(FrameSink, FrameStream), String> {
        let mut request = url
            .into_client_request()
            .map_err(|error| error.to_string())?;
        for (name, value) in headers {
            request.headers_mut().insert(
                HeaderName::from_bytes(name.as_bytes()).map_err(|error| error.to_string())?,
                HeaderValue::from_str(value)
                    .map_err(|_| format!("invalid value for header {name}"))?,
            );
        }
        let (socket, _) = tokio_tungstenite::connect_async(request)
            .await
            .map_err(|error| error.to_string())?;
        let (sink, stream) = socket.split();
        let sink = sink
            .with(|frame: String| async move {
                Ok::<_, tokio_tungstenite::tungstenite::Error>(Message::text(frame))
            })
            .sink_map_err(|error| error.to_string());
        let stream = stream
            .take_while(|message| futures::future::ready(!matches!(message, Ok(Message::Close(_)))))
            .filter_map(|message| async move {
                match message {
                    Ok(Message::Text(text)) => Some(Ok(text.to_string())),
                    // The protocol is JSON text; control frames are handled by the library.
                    Ok(_) => None,
                    Err(error) => Some(Err(error.to_string())),
                }
            });
        Ok((Box::pin(sink), Box::pin(stream)))
    }
}
