//! Carry the panel's Risco Cloud connection across the bridge without routing.
//!
//! On a two-port bridge the panel sits on a private link. Instead of forwarding or NAT,
//! the panel's cloud server is set to the bridge's own panel-side address and the bridge
//! opens its own connection to the cloud, copying bytes both ways. Only the panel's
//! address is served, one connection at a time, so nothing else on the private link can
//! reach the LAN or the internet.
use std::{
    io,
    net::{IpAddr, SocketAddr, ToSocketAddrs},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

#[derive(Clone, Debug)]
pub struct CloudRelay {
    /// The only peer served, normally the panel's IP module.
    pub panel: IpAddr,
    /// Where the panel's connection goes, e.g. `riscocloud.com`.
    pub upstream_host: String,
    pub upstream_port: u16,
    /// Close a leg that has been silent this long. The panel keeps its link alive itself.
    pub idle: Duration,
}

impl CloudRelay {
    pub fn risco_cloud(panel: IpAddr) -> Self {
        Self {
            panel,
            upstream_host: "riscocloud.com".into(),
            upstream_port: 33000,
            idle: Duration::from_secs(600),
        }
    }

    /// Listen at `at` (the bridge's panel-side address) for good, retrying if the address
    /// isn't up yet or the listener fails.
    pub async fn run(&self, at: SocketAddr) {
        loop {
            match TcpListener::bind(at).await {
                Ok(listener) => {
                    let end = self.serve(listener).await;
                    println!("Cloud relay stopped: {:?}", end.err().map(|e| e.kind()));
                }
                Err(err) => println!("Cloud relay could not listen: {:?}", err.kind()),
            }
            tokio::time::sleep(Duration::from_secs(10)).await;
        }
    }

    /// Serve until the listener fails. Each connection is resolved and dialled afresh,
    /// so a change of the cloud's addresses needs no restart.
    pub async fn serve(&self, listener: TcpListener) -> io::Result<()> {
        loop {
            let (panel, peer) = listener.accept().await?;
            if peer.ip() != self.panel {
                println!("Cloud relay refused {}", peer.ip());
                continue;
            }
            let upstream = self.dial().await;
            match upstream {
                Ok(cloud) => {
                    println!("Cloud relay connected");
                    let (sent, received, end) = pipe(panel, cloud, self.idle).await;
                    println!("Cloud relay closed: {end}; {sent} bytes up, {received} down");
                }
                Err(err) => println!("Cloud relay could not reach the cloud: {:?}", err.kind()),
            }
        }
    }
}

impl CloudRelay {
    async fn dial(&self) -> io::Result<TcpStream> {
        // A plain lookup, as for the panel itself: tokio's resolver needs a blocking
        // thread pool the appliance doesn't run, and the panel reconnects rarely.
        let addrs: Vec<_> = (self.upstream_host.as_str(), self.upstream_port)
            .to_socket_addrs()?
            .collect();
        let mut last = io::Error::from(io::ErrorKind::NotFound);
        for addr in addrs {
            match tokio::time::timeout(Duration::from_secs(15), TcpStream::connect(addr)).await {
                Ok(Ok(stream)) => return Ok(stream),
                Ok(Err(err)) => last = err,
                Err(_) => last = io::ErrorKind::TimedOut.into(),
            }
        }
        Err(last)
    }
}

async fn copy_leg(
    mut from: impl AsyncRead + Unpin,
    mut to: impl AsyncWrite + Unpin,
    idle: Duration,
) -> (u64, &'static str) {
    let mut buf = vec![0u8; 4096];
    let mut total = 0u64;
    loop {
        let n = match tokio::time::timeout(idle, from.read(&mut buf)).await {
            Err(_) => return (total, "idle"),
            Ok(Err(_)) => return (total, "read error"),
            Ok(Ok(0)) => {
                let _ = to.shutdown().await;
                return (total, "closed");
            }
            Ok(Ok(n)) => n,
        };
        if to.write_all(&buf[..n]).await.is_err() {
            return (total, "write error");
        }
        total += n as u64;
    }
}

/// Copy both ways until either side ends. Returns bytes up, bytes down and why it ended.
async fn pipe(panel: TcpStream, cloud: TcpStream, idle: Duration) -> (u64, u64, &'static str) {
    let (panel_rx, panel_tx) = panel.into_split();
    let (cloud_rx, cloud_tx) = cloud.into_split();
    let up = copy_leg(panel_rx, cloud_tx, idle);
    let down = copy_leg(cloud_rx, panel_tx, idle);
    tokio::pin!(up, down);
    // When one direction ends, give the other a moment to drain, then drop both.
    tokio::select! {
        (sent, end) = &mut up => {
            let received = tokio::time::timeout(Duration::from_secs(2), &mut down).await.map_or(0, |r| r.0);
            (sent, received, end)
        }
        (received, end) = &mut down => {
            let sent = tokio::time::timeout(Duration::from_secs(2), &mut up).await.map_or(0, |r| r.0);
            (sent, received, end)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    async fn echo_upstream() -> (TcpListener, u16) {
        let l = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = l.local_addr().unwrap().port();
        (l, port)
    }

    #[tokio::test]
    async fn relays_the_panel_both_ways() {
        let (cloud, port) = echo_upstream().await;
        let relay = CloudRelay {
            panel: Ipv4Addr::LOCALHOST.into(),
            upstream_host: "127.0.0.1".into(),
            upstream_port: port,
            idle: Duration::from_secs(5),
        };
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let at = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { relay.serve(listener).await });
        let fake_cloud = tokio::spawn(async move {
            let (mut s, _) = cloud.accept().await.unwrap();
            let mut buf = [0u8; 5];
            s.read_exact(&mut buf).await.unwrap();
            assert_eq!(&buf, b"hello");
            s.write_all(b"world").await.unwrap();
        });
        let mut panel = TcpStream::connect(at).await.unwrap();
        panel.write_all(b"hello").await.unwrap();
        let mut buf = [0u8; 5];
        tokio::time::timeout(Duration::from_secs(5), panel.read_exact(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&buf, b"world");
        fake_cloud.await.unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn refuses_anyone_but_the_panel() {
        let (cloud, port) = echo_upstream().await;
        let relay = CloudRelay {
            panel: "192.0.2.2".parse().unwrap(),
            upstream_host: "127.0.0.1".into(),
            upstream_port: port,
            idle: Duration::from_secs(5),
        };
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let at = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { relay.serve(listener).await });
        let mut stranger = TcpStream::connect(at).await.unwrap();
        let mut buf = [0u8; 1];
        // The relay drops the connection without dialling the cloud.
        let read = tokio::time::timeout(Duration::from_secs(5), stranger.read(&mut buf)).await;
        assert!(matches!(read, Ok(Ok(0)) | Ok(Err(_))));
        let dialled = tokio::time::timeout(Duration::from_millis(300), cloud.accept()).await;
        assert!(dialled.is_err(), "a refused peer must not reach the cloud");
        server.abort();
    }

    #[tokio::test]
    async fn closes_when_the_cloud_hangs_up() {
        let (cloud, port) = echo_upstream().await;
        let relay = CloudRelay {
            panel: Ipv4Addr::LOCALHOST.into(),
            upstream_host: "127.0.0.1".into(),
            upstream_port: port,
            idle: Duration::from_secs(5),
        };
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let at = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { relay.serve(listener).await });
        let fake_cloud = tokio::spawn(async move {
            let (s, _) = cloud.accept().await.unwrap();
            drop(s);
        });
        let mut panel = TcpStream::connect(at).await.unwrap();
        fake_cloud.await.unwrap();
        let mut buf = [0u8; 1];
        let read = tokio::time::timeout(Duration::from_secs(5), panel.read(&mut buf)).await;
        assert!(
            matches!(read, Ok(Ok(0)) | Ok(Err(_))),
            "panel side must close too"
        );
        server.abort();
    }
}
