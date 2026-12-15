//! A minimal, silent peer used to probe the network component's connection handling in tests.
//!
//! A `MockPeer` uses the component's own TLS and handshake code, so the node under test sees an
//! ordinary peer: the mock dials the node (the node's incoming connection) and accepts the node's
//! dial-back (the node's outgoing connection). After both handshakes the mock never sends anything
//! again, in particular it never answers pings.
//!
//! A *persistent* mock additionally reconnects: as soon as either of its connections is dropped it
//! closes the other one and dials the node again, like a peer that insists on staying connected.

use std::{
    net::{Ipv4Addr, SocketAddr},
    sync::{atomic::AtomicBool, Weak},
    time::Duration,
};

use casper_types::TimeDiff;
use futures::{future, StreamExt};
use tokio::{net::TcpListener, sync::watch, task::JoinHandle};
use tracing::error;

use super::{negotiate_handshake, server_setup_tls, tls_connect, HandshakeOutcome, NetworkContext};
use crate::{
    components::network::{
        chain_info::ChainInfo, counting_format::ConnectionId, error::ConnectionError,
        framed_transport, FramedTransport, Identity, Payload,
    },
    types::NodeId,
};

/// How long the mock waits for the node to dial back after the incoming handshake.
const DIAL_BACK_TIMEOUT: Duration = Duration::from_secs(20);

/// How long to wait for data before considering an idle connection to be open.
const OPEN_PROBE_TIMEOUT: Duration = Duration::from_millis(100);

/// How long a persistent mock waits before retrying a failed reconnection.
const RECONNECT_BACKOFF: Duration = Duration::from_millis(500);

/// A mock peer that is not yet connected to the node.
pub(crate) struct MockPeer {
    context: NetworkContext<()>,
    listener: TcpListener,
    /// Whether the mock reconnects to the node after one of its connections is dropped.
    is_persistent: bool,
}

/// A mock peer connected to the node.
pub(crate) struct ConnectedMockPeer {
    node_id: NodeId,
    /// The node under test's ID.
    peer_node_id: NodeId,
    /// The address the mock listens on and advertises to the node.
    listen_addr: SocketAddr,
    /// The address the mock dialed.
    dialed_addr: SocketAddr,
    links: Links,
}

/// The connections of a connected mock.
#[allow(clippy::large_enum_variant)]
enum Links {
    /// The test owns the connections and probes them on demand.
    Probed {
        /// The mock's local end of the connection it dialed, i.e. the peer address the node sees
        /// for its incoming connection.
        dialed_local_addr: SocketAddr,
        /// The remote address of the connection the node dialed.
        accepted_addr: SocketAddr,
        /// The connection the mock dialed, i.e. the node's *incoming* connection.
        dialed: FramedTransport,
        /// The connection the node dialed, i.e. the node's *outgoing* connection.
        accepted: FramedTransport,
    },
    /// A background task owns the connections, reconnecting whenever one is dropped.
    Persistent {
        status: watch::Receiver<PersistentStatus>,
        task: JoinHandle<()>,
    },
}

/// The state of a persistent mock's connections, as last seen by its background task.
#[derive(Clone, Debug)]
pub(crate) struct PersistentStatus {
    /// The mock's local end of its current connection to the node, if any.
    pub(crate) dialed_local_addr: Option<SocketAddr>,
    /// The remote address of the node's current connection to the mock, if any.
    pub(crate) accepted_addr: Option<SocketAddr>,
    /// How often the mock successfully reconnected to the node.
    pub(crate) reconnects: usize,
}

impl MockPeer {
    /// Creates a mock peer with a fresh identity, listening on a random localhost port.
    pub(crate) async fn new() -> Self {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("could not bind mock peer listener");
        let public_addr = listener
            .local_addr()
            .expect("listener has no local address");
        let Identity {
            secret_key,
            tls_certificate,
            network_ca,
        } = Identity::with_generated_certs().expect("could not generate mock identity");

        let context = NetworkContext {
            event_queue: None,
            our_id: NodeId::from(tls_certificate.public_key_fingerprint()),
            our_cert: tls_certificate,
            network_ca,
            secret_key,
            net_metrics: Weak::new(),
            chain_info: ChainInfo::create_for_testing(),
            node_key_pair: None,
            public_addr: Some(public_addr),
            handshake_timeout: TimeDiff::from_seconds(20),
            payload_weights: Default::default(),
            tarpit_version_threshold: None,
            tarpit_duration: TimeDiff::from_seconds(0),
            tarpit_chance: 0.0,
            max_in_flight_demands: 0,
            is_syncing: AtomicBool::new(false),
            allow_handshake: true,
        };

        MockPeer {
            context,
            listener,
            is_persistent: false,
        }
    }

    /// Sets whether the mock reconnects to the node after one of its connections is dropped.
    pub(crate) fn with_persistent(mut self, is_persistent: bool) -> Self {
        self.is_persistent = is_persistent;
        self
    }

    /// The node ID the node under test will see for this mock.
    pub(crate) fn node_id(&self) -> NodeId {
        self.context.our_id
    }

    /// The address the mock listens on and advertises to the node.
    pub(crate) fn listen_addr(&self) -> SocketAddr {
        self.listener
            .local_addr()
            .expect("listener has no local address")
    }

    /// Dials the node, completes the handshake, then accepts and completes the node's dial-back.
    ///
    /// Dials from other nodes (which may learn the mock's address via gossip) are dropped.
    pub(crate) async fn connect<P: Payload>(self, node_addr: SocketAddr) -> ConnectedMockPeer {
        let (node_id, dialed_local_addr, dialed) = self
            .dial::<P>(node_addr)
            .await
            .expect("mock could not connect to node");

        let (accepted, accepted_addr) = tokio::time::timeout(DIAL_BACK_TIMEOUT, async {
            loop {
                if let Some(accepted) = self.accept::<P>(node_id).await {
                    break accepted;
                }
            }
        })
        .await
        .expect("node did not dial back to mock peer");

        let our_id = self.context.our_id;
        let listen_addr = self.listen_addr();
        let links = if self.is_persistent {
            let (status_sender, status) = watch::channel(PersistentStatus {
                dialed_local_addr: Some(dialed_local_addr),
                accepted_addr: Some(accepted_addr),
                reconnects: 0,
            });
            let task = tokio::spawn(self.stay_connected::<P>(
                node_id,
                node_addr,
                (dialed, dialed_local_addr),
                (accepted, accepted_addr),
                status_sender,
            ));
            Links::Persistent { status, task }
        } else {
            Links::Probed {
                dialed_local_addr,
                accepted_addr,
                dialed,
                accepted,
            }
        };

        ConnectedMockPeer {
            node_id: our_id,
            peer_node_id: node_id,
            listen_addr,
            dialed_addr: node_addr,
            links,
        }
    }

    /// Dials the node and completes the handshake.
    ///
    /// Returns the node's ID, the local address of the connection and the connection itself.
    async fn dial<P: Payload>(
        &self,
        node_addr: SocketAddr,
    ) -> Result<(NodeId, SocketAddr, FramedTransport), ConnectionError> {
        let (node_id, transport) = tls_connect(&self.context, node_addr).await?;
        let local_addr = transport
            .get_ref()
            .local_addr()
            .expect("dialed connection has no local address");
        let framed = self.handshake::<P>(transport, node_id).await?;
        Ok((node_id, local_addr, framed))
    }

    /// Accepts one connection on the listener and completes the handshake if it was dialed by
    /// `node_id`. Connections from anyone else, or that fail to set up, are dropped.
    async fn accept<P: Payload>(&self, node_id: NodeId) -> Option<(FramedTransport, SocketAddr)> {
        let (stream, addr) = self.listener.accept().await.expect("mock listener failed");
        let (peer_id, transport) = match server_setup_tls(&self.context, stream).await {
            Ok(value) => value,
            Err(err) => {
                error!(mock = %self.context.our_id, %addr, %err, "PPPP mock failed TLS setup on accepted connection");
                return None;
            }
        };
        if peer_id != node_id {
            return None;
        }
        match self.handshake::<P>(transport, peer_id).await {
            Ok(framed) => Some((framed, addr)),
            Err(err) => {
                error!(mock = %self.context.our_id, %addr, %err, "PPPP mock failed handshake on accepted connection");
                None
            }
        }
    }

    async fn handshake<P: Payload>(
        &self,
        transport: super::Transport,
        peer_id: NodeId,
    ) -> Result<FramedTransport, ConnectionError> {
        let connection_id =
            ConnectionId::from_connection(transport.ssl(), self.context.our_id, peer_id);
        let framed = framed_transport(transport, self.context.chain_info.maximum_net_message_size);
        let HandshakeOutcome {
            framed_transport, ..
        } = negotiate_handshake::<P, _>(&self.context, framed, connection_id).await?;
        Ok(framed_transport)
    }

    /// Keeps a persistent mock connected: watches both connections, and as soon as one is dropped
    /// closes the other and dials the node again. Dial-backs from the node are accepted at any
    /// time.
    async fn stay_connected<P: Payload>(
        self,
        node_id: NodeId,
        node_addr: SocketAddr,
        dialed: (FramedTransport, SocketAddr),
        accepted: (FramedTransport, SocketAddr),
        status: watch::Sender<PersistentStatus>,
    ) {
        let our_id = self.context.our_id;
        let mut dialed = Some(dialed);
        let mut accepted = Some(accepted);
        let mut reconnects = 0;

        loop {
            let mut dropped = false;
            tokio::select! {
                () = closed(&mut dialed) => {
                    error!(
                        "YYYY2 dropping outgoing_connection to {}, {} (persistent mock {})",
                        node_id, node_addr, our_id
                    );
                    dialed = None;
                    dropped = true;
                }
                () = closed(&mut accepted) => {
                    let addr = accepted.take().map(|(_, addr)| addr);
                    error!(
                        "YYYY dropping incomming_connection from {}, {:?} (persistent mock {})",
                        node_id, addr, our_id
                    );
                    dropped = true;
                }
                result = self.accept::<P>(node_id) => {
                    if let Some((framed, addr)) = result {
                        error!(
                            "PPPP persistent mock {} accepted a dial-back from {}, {}",
                            our_id, node_id, addr
                        );
                        accepted = Some((framed, addr));
                    }
                }
            }

            if dropped {
                if let Some((_, addr)) = dialed.take() {
                    error!(
                        "PPPP persistent mock {} closing its connection to {} from {}",
                        our_id, node_id, addr
                    );
                }
                if let Some((_, addr)) = accepted.take() {
                    error!(
                        "PPPP persistent mock {} closing the connection {} dialed from {}",
                        our_id, node_id, addr
                    );
                }

                loop {
                    error!(
                        "PPPP persistent mock {} reconnecting to {}, {}",
                        our_id, node_id, node_addr
                    );
                    match self.dial::<P>(node_addr).await {
                        Ok((id, local_addr, framed)) => {
                            reconnects += 1;
                            error!(
                                "PPPP persistent mock {} reconnected (#{}) to {}, {} from {}: \
                                 handshake completed",
                                our_id, reconnects, id, node_addr, local_addr
                            );
                            dialed = Some((framed, local_addr));
                            break;
                        }
                        Err(err) => {
                            error!(
                                %err,
                                "PPPP persistent mock {} could not reconnect to {}, {}",
                                our_id, node_id, node_addr
                            );
                            tokio::time::sleep(RECONNECT_BACKOFF).await;
                        }
                    }
                }
            }

            status.send_replace(PersistentStatus {
                dialed_local_addr: dialed.as_ref().map(|(_, addr)| *addr),
                accepted_addr: accepted.as_ref().map(|(_, addr)| *addr),
                reconnects,
            });
        }
    }
}

impl ConnectedMockPeer {
    pub(crate) fn node_id(&self) -> NodeId {
        self.node_id
    }

    /// The address the mock listens on and advertises to the node.
    pub(crate) fn listen_addr(&self) -> SocketAddr {
        self.listen_addr
    }

    /// The mock's local end of the connection it dialed, i.e. the peer address the node logs for
    /// its incoming connection from this mock.
    pub(crate) fn dialed_local_addr(&self) -> Option<SocketAddr> {
        match &self.links {
            Links::Probed {
                dialed_local_addr, ..
            } => Some(*dialed_local_addr),
            Links::Persistent { status, .. } => status.borrow().dialed_local_addr,
        }
    }

    /// The node's end of the connection it dialed to this mock.
    pub(crate) fn accepted_remote_addr(&self) -> Option<SocketAddr> {
        match &self.links {
            Links::Probed { accepted_addr, .. } => Some(*accepted_addr),
            Links::Persistent { status, .. } => status.borrow().accepted_addr,
        }
    }

    /// The current state of a persistent mock, `None` if the mock is not persistent.
    pub(crate) fn persistent_status(&self) -> Option<PersistentStatus> {
        match &self.links {
            Links::Probed { .. } => None,
            Links::Persistent { status, .. } => Some(status.borrow().clone()),
        }
    }

    /// Whether the connection the mock dialed (the node's incoming connection) is still open.
    pub(crate) async fn dialed_is_open(&mut self) -> bool {
        match &mut self.links {
            Links::Probed { dialed, .. } => {
                let open = is_open(dialed).await;
                if !open {
                    error!(
                        "YYYY2 dropping outgoing_connection to {}, {}",
                        self.peer_node_id, self.dialed_addr
                    );
                }
                open
            }
            Links::Persistent { status, .. } => status.borrow().dialed_local_addr.is_some(),
        }
    }

    /// Whether the connection the node dialed (the node's outgoing connection) is still open.
    pub(crate) async fn accepted_is_open(&mut self) -> bool {
        match &mut self.links {
            Links::Probed {
                accepted,
                accepted_addr,
                ..
            } => {
                let open = is_open(accepted).await;
                if !open {
                    error!(
                        "YYYY dropping incomming_connection from {}, {}",
                        self.peer_node_id, accepted_addr
                    );
                }
                open
            }
            Links::Persistent { status, .. } => status.borrow().accepted_addr.is_some(),
        }
    }
}

impl Drop for ConnectedMockPeer {
    fn drop(&mut self) {
        if let Links::Persistent { task, .. } = &self.links {
            task.abort();
        }
    }
}

/// Probes a connection without writing to it: frames the node sent are discarded, EOF or an error
/// means closed, and silence means open.
async fn is_open(framed: &mut FramedTransport) -> bool {
    loop {
        match tokio::time::timeout(OPEN_PROBE_TIMEOUT, framed.next()).await {
            Err(_elapsed) => return true,
            Ok(Some(Ok(_frame))) => continue,
            Ok(Some(Err(_))) | Ok(None) => return false,
        }
    }
}

/// Resolves once the connection is closed, discarding any frames the node sends. Never resolves
/// if there is no connection.
async fn closed(connection: &mut Option<(FramedTransport, SocketAddr)>) {
    match connection {
        Some((framed, _)) => while let Some(Ok(_frame)) = framed.next().await {},
        None => future::pending().await,
    }
}
