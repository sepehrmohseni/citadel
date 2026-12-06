//! A single-use loopback relay, for drivers that can only connect to a host and port.
//!
//! The MySQL driver opens its own TCP socket, so it cannot be handed an SSH channel. The relay
//! dials the route first (so an unreachable server is reported as such), then listens on a random
//! loopback port for exactly one connection, pipes it to the route and stops listening. Anyone else
//! connecting in that moment would still need the database password, and would make Citadel's own
//! connection fail rather than succeed silently.

use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;

use futures::future::BoxFuture;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tokio::time::timeout;

use crate::Dialer;

const ACCEPT_WAIT: Duration = Duration::from_secs(30);

pub(crate) struct Relay {
    pub(crate) addr: SocketAddr,
    task: JoinHandle<()>,
}

impl Relay {
    pub(crate) fn open<'a>(dial: &'a Dialer) -> BoxFuture<'a, io::Result<Self>> {
        Box::pin(async move {
            let mut upstream = dial().await?;
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
            let addr = listener.local_addr()?;
            let task = tokio::spawn(async move {
                let accepted = timeout(ACCEPT_WAIT, listener.accept()).await;
                drop(listener);
                let Ok(Ok((mut inbound, _))) = accepted else {
                    return;
                };
                let _ = inbound.set_nodelay(true);
                if let Err(e) = tokio::io::copy_bidirectional(&mut inbound, &mut upstream).await {
                    tracing::debug!(error = %e, "database relay closed");
                }
            });
            Ok(Self { addr, task })
        })
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use tokio::io::{AsyncReadExt, AsyncWriteExt, duplex};
    use tokio::net::TcpStream;

    use super::*;
    use crate::Stream;

    #[tokio::test]
    async fn pipes_one_connection_then_stops_listening() {
        let (near, mut far) = duplex(1024);
        let slot = Arc::new(std::sync::Mutex::new(Some(near)));
        let dial: Dialer = Arc::new(move || {
            let slot = slot.clone();
            Box::pin(async move {
                let s = slot
                    .lock()
                    .map_err(|_| io::Error::other("poisoned"))?
                    .take()
                    .ok_or_else(|| io::Error::other("dialled twice"))?;
                Ok(Box::new(s) as Stream)
            })
        });
        let relay = Relay::open(&dial).await.unwrap();
        let mut client = TcpStream::connect(relay.addr).await.unwrap();
        client.write_all(b"ping").await.unwrap();
        let mut buf = [0u8; 4];
        far.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"ping");
        far.write_all(b"pong").await.unwrap();
        client.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"pong");
        // The listener is gone after the first connection.
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(TcpStream::connect(relay.addr).await.is_err());
    }

    #[tokio::test]
    async fn reports_an_unreachable_route_before_listening() {
        let dial: Dialer = Arc::new(|| {
            Box::pin(async { Err(io::Error::new(io::ErrorKind::ConnectionRefused, "refused")) })
        });
        let err = Relay::open(&dial).await.err().unwrap();
        assert_eq!(err.kind(), io::ErrorKind::ConnectionRefused);
    }
}
