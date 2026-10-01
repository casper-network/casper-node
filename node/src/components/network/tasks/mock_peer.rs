//! A minimal, silent peer used to probe the network component's connection handling in tests.
//!
//! A `MockPeer` uses the component's own TLS and handshake code, so the node under test sees an
//! ordinary peer: the mock dials the node (the node's incoming connection) and accepts the node's
//! dial-back (the node's outgoing connection). After both handshakes the mock never sends anything
//! again, in particular it never answers pings.

use std::{
    net::{Ipv4Addr, SocketAddr},
    sync::{atomic::AtomicBool, Weak},
    time::Duration,
};

use casper_types::TimeDiff;
use futures::StreamExt;
use tokio::net::TcpListener;
use tracing::error;

use super::{negotiate_handshake, server_setup_tls, tls_connect, HandshakeOutcome, NetworkContext};
use crate::{
    components::network::{
        chain_info::ChainInfo, counting_format::ConnectionId, framed_transport, FramedTransport,
        Identity, Payload,
    },
    types::NodeId,
};

/// How long the mock waits for the node to dial back after the incoming handshake.
const DIAL_BACK_TIMEOUT: Duration = Duration::from_secs(20);

/// How long to wait for data before considering an idle connection to be open.
const OPEN_PROBE_TIMEOUT: Duration = Duration::from_millis(100);

/// A mock peer that is not yet connected to the node.
pub(crate) struct MockPeer {
    context: NetworkContext<()>,
    listener: TcpListener,
}

/// A mock peer holding both of its connections to the node.
pub(crate) struct ConnectedMockPeer {
    node_id: NodeId,
    /// The node under test's ID.
    peer_node_id: NodeId,
    /// The address the mock listens on and advertises to the node.
    listen_addr: SocketAddr,
    /// The address the mock dialed.
    dialed_addr: SocketAddr,
    /// The mock's local end of the connection it dialed, i.e. the peer address the node sees for
    /// its incoming connection.
    dialed_local_addr: SocketAddr,
    /// The remote address of the connection the node dialed.
    accepted_addr: SocketAddr,
    /// The connection the mock dialed, i.e. the node's *incoming* connection.
    dialed: FramedTransport,
    /// The connection the node dialed, i.e. the node's *outgoing* connection.
    accepted: FramedTransport,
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

        MockPeer { context, listener }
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
        let (node_id, transport) = tls_connect(&self.context, node_addr)
            .await
            .expect("mock could not establish TLS to node");
        let dialed_local_addr = transport
            .get_ref()
            .local_addr()
            .expect("dialed connection has no local address");
        let dialed = self.handshake::<P>(transport, node_id).await;

        let (accepted, accepted_addr) = tokio::time::timeout(DIAL_BACK_TIMEOUT, async {
            loop {
                let (stream, addr) = self.listener.accept().await.expect("mock listener failed");
                let (peer_id, transport) = server_setup_tls(&self.context, stream)
                    .await
                    .expect("mock could not accept TLS from node");
                if peer_id == node_id {
                    break (self.handshake::<P>(transport, peer_id).await, addr);
                }
            }
        })
        .await
        .expect("node did not dial back to mock peer");

        ConnectedMockPeer {
            node_id: self.context.our_id,
            peer_node_id: node_id,
            listen_addr: self.listen_addr(),
            dialed_addr: node_addr,
            dialed_local_addr,
            accepted_addr,
            dialed,
            accepted,
        }
    }

    async fn handshake<P: Payload>(
        &self,
        transport: super::Transport,
        peer_id: NodeId,
    ) -> FramedTransport {
        let connection_id =
            ConnectionId::from_connection(transport.ssl(), self.context.our_id, peer_id);
        let framed = framed_transport(transport, self.context.chain_info.maximum_net_message_size);
        let HandshakeOutcome {
            framed_transport, ..
        } = negotiate_handshake::<P, _>(&self.context, framed, connection_id)
            .await
            .expect("mock handshake failed");
        framed_transport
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
    pub(crate) fn dialed_local_addr(&self) -> SocketAddr {
        self.dialed_local_addr
    }

    /// The node's end of the connection it dialed to this mock.
    pub(crate) fn accepted_remote_addr(&self) -> SocketAddr {
        self.accepted_addr
    }

    /// Whether the connection the mock dialed (the node's incoming connection) is still open.
    pub(crate) async fn dialed_is_open(&mut self) -> bool {
        let open = is_open(&mut self.dialed).await;
        if !open {
            error!(
                "YYYY2 dropping outgoing_connection to {}, {}",
                self.peer_node_id, self.dialed_addr
            );
        }
        open
    }

    /// Whether the connection the node dialed (the node's outgoing connection) is still open.
    pub(crate) async fn accepted_is_open(&mut self) -> bool {
        let open = is_open(&mut self.accepted).await;
        if !open {
            error!(
                "YYYY dropping incomming_connection from {}, {}",
                self.peer_node_id, self.accepted_addr
            );
        }
        open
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
