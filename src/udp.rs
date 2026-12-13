
use std::sync::Arc;
use futures::future::try_join;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::time::{Duration, Instant};
use std::io::ErrorKind::Other;
use tokio::net::UdpSocket;
use tokio::time;
use log::*;
use futures::StreamExt;
use futures::{
    channel::{
        mpsc::{
            UnboundedReceiver,
            UnboundedSender,
            unbounded
        }
    }
};

use tokio_util::sync::CancellationToken;

use crate::dns::DNSResolve;
use rproxy::Settings;

#[allow(dead_code)]
enum MessageType{
    Data,
    Terminate,
    Dns
}

type Tx=UnboundedSender<(SocketAddr, Vec<u8>, MessageType)>;
type Rx=UnboundedReceiver<(SocketAddr, Vec<u8>, MessageType)>;

/// A client tunnel idle for longer than this is terminated (checked every 5 s).
const CLIENT_IDLE_TIMEOUT: Duration = Duration::from_secs(120);

/// Idle time of a client tunnel, measured on the monotonic clock.
///
/// Durations are never derived from the wall clock (`SystemTime`): an NTP or manual step of
/// the wall clock must neither panic the relay (a backward step made `elapsed()` fail) nor
/// expire every tunnel at once (a forward step). `Instant` is monotonic; the saturating
/// subtraction keeps the function total even for an out-of-order pair.
fn idle_for(last_seen: Instant, now: Instant) -> Duration {
    now.saturating_duration_since(last_seen)
}

fn is_idle_expired(last_seen: Instant, now: Instant) -> bool {
    idle_for(last_seen, now).as_secs() > CLIENT_IDLE_TIMEOUT.as_secs()
}

/// Logs the first error of a run of identical per-datagram failures, then every 1000th,
/// so a persistent failure is visible without flooding the journal.
struct ErrorThrottle {
    count: u64,
}

impl ErrorThrottle {
    fn new() -> Self { ErrorThrottle { count: 0 } }
    fn should_log(&mut self) -> bool {
        self.count += 1;
        self.count == 1 || self.count.is_multiple_of(1000)
    }
}

struct UDPPeerPair {
    client: SocketAddr,
    remote: SocketAddr,
    send: Tx,
    recv: Rx
}

impl UDPPeerPair {

    async fn run(mut self) -> Result<(), std::io::Error>{
        let socket = match UdpSocket::bind("0.0.0.0:0").await {
            Ok(s) => Arc::new(s),
            Err(e) => {
                // e.g. EMFILE. Only this client's tunnel fails; the listener keeps running and a
                // later datagram from the client retries (the dropped receiver marks it stale).
                warn!("{}:{} cannot open an upstream socket: {:?}", self.client.ip(), self.client.port(), e);
                return Err(e);
            }
        };
        // let (mut socket_recv, mut socket_send) = socket.split();
        let socket_recv = socket.clone();
        let socket_send = socket.clone();
        let client_peer = self.client;
        let _tx = self.send.clone();
        let remote_addr = self.remote;
        let (ctrl_tx, mut ctrl_rx) = unbounded::<MessageType>();

        let client_to_remote_proc = async move {
            // let mut buf: Vec<u8> = vec![0;1024*10];
            loop{

                if let Some((_peer, buf, msg_type)) = self.recv.next().await {

                    if let MessageType::Terminate = msg_type {
                        debug!("{}:{} sends TERMINATE signal", client_peer.ip(), client_peer.port());
                        let _ = ctrl_tx.unbounded_send(MessageType::Terminate);
                        break;
                    }
                    // debug!("Forward {} bytes from {}", buf.len(), _peer);

                    match socket_send.send_to(&buf[..], &remote_addr).await {
                        Ok(_sz) => {

                        },
                        Err(e) => {
                            warn!("{}:{} send_to failed: {:?}", client_peer.ip(), client_peer.port(), e);
                            let _ = ctrl_tx.unbounded_send(MessageType::Terminate);
                            break;
                        }
                    }
                } else {
                    // Channel closed — sender was dropped (client timed out or cleaned up)
                    debug!("{}:{} channel closed", client_peer.ip(), client_peer.port());
                    let _ = ctrl_tx.unbounded_send(MessageType::Terminate);
                    break;
                }
            }
            Ok(())
        };
        let remote_to_client_proc = async move {
            let mut buf: Vec<u8> = vec![0;1024*10];
            loop{
                tokio::select! {
                    x = socket_recv.recv_from(&mut buf) => {
                        if let Ok((_size, _peer)) = x {
                            // debug!("Recv {} bytes to {}", _size, client_peer);
                            match _tx.unbounded_send((client_peer, Vec::from(&buf[.._size]), MessageType::Data)) {
                                Ok(_sz) => {

                                },
                                Err(_e) => {
                                    return Err(std::io::Error::from(Other));
                                }
                            }
                        }
                    },
                    y = ctrl_rx.next() => {
                        if let Some(msg_type) = y{
                            if let MessageType::Terminate = msg_type {
                                debug!("{}:{} recvs TERMINATE signal", client_peer.ip(), client_peer.port());
                                break;
                            }
                        } else {
                            // ctrl channel closed — other side exited
                            debug!("{}:{} ctrl channel closed", client_peer.ip(), client_peer.port());
                            break;
                        }
                    }
                }
            }
            Ok(())
        };
        let _ = try_join(client_to_remote_proc, remote_to_client_proc).await;
        debug!("{}:{} exits", client_peer.ip(), client_peer.port());
        Ok(())
    }

}
struct UDPProxy<'a> {
    addr: &'a String,
    remote: &'a String,
    dns: Vec<String>,
    client_tunnels: HashMap<SocketAddr, (Tx, Instant)>,
    settings: Arc<Settings>,
    cancel: CancellationToken,
}

impl<'a> DNSResolve<'a> for UDPProxy<'a>{
    fn remote(&self) ->  &String {
        self.remote
    }

    fn dns(&self) ->  &Vec<String>  {
        &self.dns
    }

    fn reset_dns(&mut self,d: &[String]) -> usize {
        self.dns = d.to_vec();
        d.len()
    }

}


impl<'a> UDPProxy<'a> {

    async fn run(&mut self) -> Result<(), std::io::Error> {
        let socket = match UdpSocket::bind(&self.addr).await {
            Ok(s) => Arc::new(s),
            Err(e) => {
                // Surface the failure to the caller (the supervisor retries).
                error!("Failed to bind UDP {}, err={:?}", self.addr, e);
                return Err(e);
            }
        };
        match socket.local_addr() {
            Ok(a) => info!("Listening on {}", a),
            Err(_) => info!("Listening on {}", self.addr),
        }
        // let server: Vec<_> = self.remote
        //                     .to_socket_addrs()
        //                     .expect("Unable to resolve domain")
        //                     .collect();

        // let _remote = server[0];
        // resolve() is infallible by contract (it keeps the last good answer); never unwrap it.
        let _ = self.resolve().await;
        let mut dns_timeout = time::interval(tokio::time::Duration::from_secs(30));
        let mut _remote = self.target();
        // let (mut socket_recv, mut socket_send) = socket.split();
        let socket_recv = socket.clone();
        let socket_send = socket.clone();
        let cancel_token = self.cancel.clone();
        let (tx, mut rx) = unbounded::<(SocketAddr, Vec<u8>,  MessageType)>();
        let remote_to_client_proc = async move {
            let mut send_errors = ErrorThrottle::new();
            while let Some((peer, buf, _msg_type)) = rx.next().await {
                // debug!("Forward {} bytes to {}", buf.len(), peer);
                match socket_send.send_to(&buf[..], &peer).await {
                    Ok(_sz) => {

                    },
                    Err(e) => {
                        // A failed reply datagram (EPERM from a filter, ENETUNREACH during a
                        // route change, ENOBUFS, ...) loses that datagram only. It must not
                        // end the listener task.
                        if send_errors.should_log() {
                            warn!("send_to {}:{} failed ({} so far): {:?}", peer.ip(), peer.port(), send_errors.count, e);
                        }
                    }
                }
            }
            Ok(())

        };
        // let mut client_run_procs: Vec<JoinHandle<Result<(), io::Error>> > = Vec::new();

        let client_to_proxy_proc = async move {
            let mut buf: Vec<u8> = vec![0;1024*256];
            let empty: Vec<u8> = vec![0;0];
            let mut time_out1 = time::interval(tokio::time::Duration::from_secs(5));
            let mut bad_remote = ErrorThrottle::new();
            loop{

                tokio::select! {
                    data = socket_recv.recv_from(&mut buf) => {
                        match data {
                            Ok((size, peer)) => {
                                // Check if tunnel still has a working channel
                                let needs_new_tunnel = match self.client_tunnels.get(&peer) {
                                    Some((tx, _)) => tx.is_closed(),
                                    None => true,
                                };

                                if needs_new_tunnel {
                                    // Remove stale entry if it exists
                                    if self.client_tunnels.contains_key(&peer) {
                                        info!("Replacing stale tunnel for {}:{}", peer.ip(), peer.port());
                                        self.client_tunnels.remove(&peer);
                                    }

                                    let max_tunnels = self.settings.max_client_tunnels;
                                    if self.client_tunnels.len() >= max_tunnels {
                                        warn!("Client tunnel limit reached ({}), rejecting {}:{}", max_tunnels, peer.ip(), peer.port());
                                        continue;
                                    }

                                    let remote_addr = match _remote.parse::<SocketAddr>() {
                                        Ok(a) => a,
                                        Err(_) => {
                                            // No resolved address yet (lookup failing): drop the
                                            // datagram, keep the listener; resolve retries every 30 s.
                                            if bad_remote.should_log() {
                                                warn!("Remote {} is not resolved; dropping datagram from {}:{}", _remote, peer.ip(), peer.port());
                                            }
                                            continue;
                                        }
                                    };
                                    info!("New client {}:{} is added", peer.ip(), peer.port());
                                    let (_s, _r) = unbounded::<(SocketAddr, Vec<u8>,  MessageType)>();
                                    self.client_tunnels.insert(peer, (_s, Instant::now()));
                                    let c = UDPPeerPair {
                                        client : peer,
                                        remote: remote_addr,
                                        send: tx.clone(),
                                        recv: _r
                                    };
                                    tokio::spawn(c.run());
                                }

                                if let Some((tx, tm)) = self.client_tunnels.get_mut(&peer) {
                                    if tx.unbounded_send((peer, Vec::from(&buf[..size]), MessageType::Data)).is_err() {
                                        warn!("Failed to send data to tunnel for {}:{}, removing", peer.ip(), peer.port());
                                        self.client_tunnels.remove(&peer);
                                    } else {
                                        *tm = Instant::now();
                                    }
                                }
                            },
                            Err(e) => {
                                match e.kind() {
                                    // Per-datagram conditions (ICMP-reported on some platforms):
                                    // the socket is still usable.
                                    std::io::ErrorKind::ConnectionReset
                                    | std::io::ErrorKind::ConnectionRefused
                                    | std::io::ErrorKind::Interrupted
                                    | std::io::ErrorKind::WouldBlock => {
                                        debug!("recv_from {} transient error {:?}", self.addr, e);
                                    }
                                    _ => {
                                        // Surface it: the supervisor restarts the listener.
                                        warn!("recv_from {:?} returned error {}, {:?}", socket_recv, e, e);
                                        return Err(e);
                                    }
                                }
                            }
                        }
                    },
                    _ = dns_timeout.tick() => {
                        let _ = self.resolve().await;
                        _remote = self.target();
                    },
                    _ = time_out1.tick() =>{
                        debug!("Tick");
                        let now = Instant::now();
                        let mut tbd: Vec<SocketAddr> = Vec::new();
                        for (k, v) in self.client_tunnels.iter(){
                            let sec = idle_for(v.1, now).as_secs();
                            if is_idle_expired(v.1, now) {
                                info!("Client {}:{} is timeout({}s)", k.ip(), k.port(), sec);
                                let _ = v.0.unbounded_send((*k, empty.clone(), MessageType::Terminate));
                                tbd.push(k.to_owned());
                            } else {
                                debug!("Client {}:{} is good. ({}s)", k.ip(), k.port(), sec);
                            }
                        }

                        for k in tbd{
                            self.client_tunnels.remove(&k);
                        }

                    },
                    _ = cancel_token.cancelled() => {
                        info!("UDP proxy {} shutting down (existing tunnels will drain)", self.addr);
                        // Send terminate to all active tunnels
                        for (k, (tx, _)) in self.client_tunnels.iter() {
                            let _ = tx.unbounded_send((*k, empty.clone(), MessageType::Terminate));
                        }
                        self.client_tunnels.clear();
                        break;
                    }
                }
            }
            Ok::<(), std::io::Error>(())
        };
        // client_to_proxy_proc.await;
        // An error ends the listener and is returned to the caller (never a panic).
        try_join(client_to_proxy_proc, remote_to_client_proc).await?;
        Ok(())
    }
}

pub async fn udp_proxy(local: &String,
    remote: &String, settings: Arc<Settings>, cancel: CancellationToken) -> Result<(), std::io::Error>
{
    info!("Start service in UDP mode {}->{} (max_client_tunnels={})",
        local, remote, settings.max_client_tunnels);
    let mut server = UDPProxy {
        addr: local,
        remote,
        dns: vec![],
        client_tunnels: HashMap::new(),
        settings,
        cancel,
    };
    return server.run().await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_is_measured_on_the_monotonic_clock() {
        let t0 = Instant::now();
        assert_eq!(idle_for(t0, t0 + Duration::from_secs(7)), Duration::from_secs(7));
        assert!(!is_idle_expired(t0, t0 + Duration::from_secs(120)));
        assert!(is_idle_expired(t0, t0 + Duration::from_secs(121)));
    }

    #[test]
    fn out_of_order_instants_never_panic() {
        // The former SystemTime::elapsed().unwrap() panicked when the stored time was later than
        // "now" (backward wall-clock step). The monotonic version is total: it saturates to zero.
        let t0 = Instant::now();
        let later = t0 + Duration::from_secs(3600);
        assert_eq!(idle_for(later, t0), Duration::ZERO);
        assert!(!is_idle_expired(later, t0));
    }

    #[test]
    fn error_throttle_logs_first_and_every_thousandth() {
        let mut t = ErrorThrottle::new();
        let mut logged = Vec::new();
        for _ in 0..2500 {
            if t.should_log() {
                logged.push(t.count);
            }
        }
        assert_eq!(logged, vec![1, 1000, 2000]);
    }
}
