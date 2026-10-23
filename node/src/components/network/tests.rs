//! Tests for the `network` component.
//!
//! Calling these "unit tests" would be a bit of a misnomer, since they deal mostly with multiple
//! instances of `net` arranged in a network.

use std::{
    collections::{HashMap, HashSet},
    fmt::{self, Debug, Display, Formatter},
    net::SocketAddr,
    sync::Arc,
    time::{Duration, Instant},
};

use derive_more::From;
use futures::FutureExt;
use prometheus::Registry;
use reactor::ReactorEvent;
use serde::{Deserialize, Serialize};
use smallvec::smallvec;
use tokio::time;
use tracing::{debug, error, info};

use super::{
    chain_info::ChainInfo,
    outgoing::OutgoingState,
    symmetry::ConnectionSymmetry,
    tasks::mock_peer::{ConnectedMockPeer, MockPeer},
    Event as NetworkEvent, FromIncoming, GossipedAddress, Identity, MessageKind, Network, Payload,
    PING_INTERVAL, PING_RETRIES, PING_TIMEOUT,
};
use crate::{
    components::{
        gossiper::{self, GossipItem, Gossiper},
        network,
        network::{blocklist::BlocklistJustification, config::DisconnectionPolicy, Message as NetMessage},
        Component, InitializedComponent,
    },
    effect::{
        announcements::{ControlAnnouncement, GossiperAnnouncement, PeerBehaviorAnnouncement},
        incoming::GossiperIncoming,
        requests::{
            BeginGossipRequest, ChainspecRawBytesRequest, ContractRuntimeRequest, NetworkRequest,
            StorageRequest,
        },
        EffectBuilder, EffectExt, Effects,
    },
    protocol,
    reactor::{self, main_reactor::Config, EventQueueHandle, Finalize, Reactor, Runner},
    testing::{
        self, init_logging,
        network::{NetworkedReactor, Nodes, TestingNetwork},
        ConditionCheckReactor,
    },
    types::{NodeId, SyncHandling, ValidatorMatrix},
    NodeRng,
};
use casper_types::{testing::TestRng, Chainspec, ChainspecRawBytes, SecretKey};
use crate::components::network::health::{Nonce, TaggedTimestamp};

/// Test-reactor event.
#[derive(Debug, From, Serialize)]
enum Event {
    #[from]
    Net(#[serde(skip_serializing)] NetworkEvent<Message>),
    #[from]
    AddressGossiper(#[serde(skip_serializing)] gossiper::Event<GossipedAddress>),
    #[from]
    NetworkRequest(#[serde(skip_serializing)] NetworkRequest<Message>),
    #[from]
    ControlAnnouncement(ControlAnnouncement),
    #[from]
    AddressGossiperAnnouncement(#[serde(skip_serializing)] GossiperAnnouncement<GossipedAddress>),
    #[from]
    BeginAddressGossipRequest(BeginGossipRequest<GossipedAddress>),
    /// An incoming network message with an address gossiper protocol message.
    AddressGossiperIncoming(GossiperIncoming<GossipedAddress>),
    #[from]
    BlocklistAnnouncement(PeerBehaviorAnnouncement),
}

impl ReactorEvent for Event {
    fn is_control(&self) -> bool {
        matches!(self, Event::ControlAnnouncement(_))
    }

    fn try_into_control(self) -> Option<ControlAnnouncement> {
        if let Self::ControlAnnouncement(ctrl_ann) = self {
            Some(ctrl_ann)
        } else {
            None
        }
    }
}

impl From<NetworkRequest<gossiper::Message<GossipedAddress>>> for Event {
    fn from(request: NetworkRequest<gossiper::Message<GossipedAddress>>) -> Self {
        Event::NetworkRequest(request.map_payload(Message::from))
    }
}

impl From<NetworkRequest<Message>> for NetworkEvent<Message> {
    fn from(request: NetworkRequest<Message>) -> NetworkEvent<Message> {
        NetworkEvent::NetworkRequest {
            req: Box::new(request),
        }
    }
}

impl From<NetworkRequest<protocol::Message>> for Event {
    fn from(_request: NetworkRequest<protocol::Message>) -> Self {
        unreachable!()
    }
}

impl From<StorageRequest> for Event {
    fn from(_request: StorageRequest) -> Self {
        unreachable!()
    }
}

impl From<ChainspecRawBytesRequest> for Event {
    fn from(_request: ChainspecRawBytesRequest) -> Self {
        unreachable!()
    }
}

impl From<ContractRuntimeRequest> for Event {
    fn from(_request: ContractRuntimeRequest) -> Self {
        unreachable!()
    }
}

impl FromIncoming<Message> for Event {
    fn from_incoming(sender: NodeId, payload: Message) -> Self {
        match payload {
            Message::AddressGossiper(message) => Event::AddressGossiperIncoming(GossiperIncoming {
                sender,
                message: Box::new(message),
            }),
        }
    }
}

impl Display for Event {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        Debug::fmt(self, f)
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, From)]
enum Message {
    #[from]
    AddressGossiper(gossiper::Message<GossipedAddress>),
}

impl Display for Message {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        Debug::fmt(self, f)
    }
}

impl Payload for Message {
    #[inline]
    fn message_kind(&self) -> MessageKind {
        match self {
            Message::AddressGossiper(_) => MessageKind::AddressGossip,
        }
    }

    fn incoming_resource_estimate(&self, _weights: &super::EstimatorWeights) -> u32 {
        0
    }

    fn is_unsafe_for_syncing_peers(&self) -> bool {
        false
    }
}

/// Test reactor.
///
/// Runs a single network.
#[derive(Debug)]
struct TestReactor {
    net: Network<Event, Message>,
    address_gossiper: Gossiper<{ GossipedAddress::ID_IS_COMPLETE_ITEM }, GossipedAddress>,
}

impl Reactor for TestReactor {
    type Event = Event;
    type Config = Config;
    type Error = anyhow::Error;

    fn dispatch_event(
        &mut self,
        effect_builder: EffectBuilder<Self::Event>,
        rng: &mut NodeRng,
        event: Self::Event,
    ) -> Effects<Self::Event> {
        match event {
            Event::Net(ev) => {
                reactor::wrap_effects(Event::Net, self.net.handle_event(effect_builder, rng, ev))
            }
            Event::AddressGossiper(event) => reactor::wrap_effects(
                Event::AddressGossiper,
                self.address_gossiper
                    .handle_event(effect_builder, rng, event),
            ),
            Event::NetworkRequest(req) => reactor::wrap_effects(
                Event::Net,
                self.net.handle_event(effect_builder, rng, req.into()),
            ),
            Event::ControlAnnouncement(ctrl_ann) => {
                unreachable!("unhandled control announcement: {}", ctrl_ann)
            }
            Event::AddressGossiperAnnouncement(GossiperAnnouncement::NewCompleteItem(
                gossiped_address,
            )) => reactor::wrap_effects(
                Event::Net,
                self.net.handle_event(
                    effect_builder,
                    rng,
                    NetworkEvent::PeerAddressReceived(gossiped_address),
                ),
            ),

            Event::AddressGossiperAnnouncement(GossiperAnnouncement::GossipReceived { .. }) => {
                // We do not care about the announcement of a new gossiped item in this test.
                Effects::new()
            }
            Event::AddressGossiperAnnouncement(GossiperAnnouncement::FinishedGossiping(_)) => {
                // We do not care about the announcement of gossiping finished in this test.
                Effects::new()
            }
            Event::AddressGossiperAnnouncement(GossiperAnnouncement::NewItemBody { .. }) => {
                // Addresses shouldn't have an item body when gossiped.
                Effects::new()
            }
            Event::BeginAddressGossipRequest(ev) => reactor::wrap_effects(
                Event::AddressGossiper,
                self.address_gossiper
                    .handle_event(effect_builder, rng, ev.into()),
            ),
            Event::AddressGossiperIncoming(incoming) => reactor::wrap_effects(
                Event::AddressGossiper,
                self.address_gossiper
                    .handle_event(effect_builder, rng, incoming.into()),
            ),
            Event::BlocklistAnnouncement(announcement) => {
                let event = NetworkEvent::BlocklistAnnouncement(announcement);
                reactor::wrap_effects(
                    Event::Net,
                    self.net.handle_event(effect_builder, rng, event),
                )
            }
        }
    }

    fn new(
        cfg: Self::Config,
        _chainspec: Arc<Chainspec>,
        _chainspec_raw_bytes: Arc<ChainspecRawBytes>,
        our_identity: Identity,
        registry: &Registry,
        _event_queue: EventQueueHandle<Self::Event>,
        rng: &mut NodeRng,
    ) -> anyhow::Result<(Self, Effects<Self::Event>)> {
        let secret_key = SecretKey::random(rng);
        let allow_handshake = cfg.node.sync_handling != SyncHandling::Isolated;
        let mut net = Network::new(
            cfg.network.clone(),
            our_identity,
            None,
            registry,
            ChainInfo::create_for_testing(),
            ValidatorMatrix::new_with_validator(Arc::new(secret_key)),
            allow_handshake,
        )?;
        let gossiper_config = gossiper::Config::new_with_small_timeouts();
        let address_gossiper = Gossiper::<{ GossipedAddress::ID_IS_COMPLETE_ITEM }, _>::new(
            "address_gossiper",
            gossiper_config,
            registry,
        )?;

        net.start_initialization();
        let effects = smallvec![async { smallvec![Event::Net(NetworkEvent::Initialize)] }.boxed()];

        Ok((
            TestReactor {
                net,
                address_gossiper,
            },
            effects,
        ))
    }
}

impl NetworkedReactor for TestReactor {
    fn node_id(&self) -> NodeId {
        self.net.node_id()
    }
}

impl Finalize for TestReactor {
    fn finalize(self) -> futures::future::BoxFuture<'static, ()> {
        self.net.finalize()
    }
}

/// Checks whether or not a given network with potentially blocked nodes is completely connected.
fn network_is_complete(
    blocklist: &HashSet<NodeId>,
    nodes: &HashMap<NodeId, Runner<ConditionCheckReactor<TestReactor>>>,
) -> bool {
    // Collect expected nodes.
    let expected: HashSet<_> = nodes
        .keys()
        .filter(|&node_id| !blocklist.contains(node_id))
        .copied()
        .collect();

    for (node_id, node) in nodes {
        let net = &node.reactor().inner().net;
        // TODO: Ensure the connections are symmetrical.
        let peers: HashSet<_> = net.peers().into_keys().collect();

        let mut missing = expected.difference(&peers);

        if let Some(first_missing) = missing.next() {
            // We only allow loopbacks to be missing.
            if first_missing != node_id {
                return false;
            }
        }

        if missing.next().is_some() {
            // We have at least two missing, which cannot be.
            return false;
        }
    }
    true
}

async fn check_permit_release(
    node_id: NodeId,
    rng: &mut TestRng,
    network: &mut TestingNetwork<TestReactor>,
    has_persistent_client: bool,
    timeout: Duration,
) {
    let peers = network
        .nodes()
        .get(&node_id)
        .map(|runner| {
            runner
                .reactor()
                .inner()
                .net
                .peers()
                .into_keys()
                .collect::<Vec<NodeId>>()
        })
        .expect("must get peer ids");

    time::sleep(timeout).await;

    // Count the number of senders we have to drop, which have a 1-1 correspondence for every permit
    // held
    let expected_number_of_permits_held = network
        .nodes()
        .get(&node_id)
        .map(|runner| {
            runner
                .reactor()
                .inner()
                .net
                .outgoing_manager
                .number_of_incoming_readers()
        })
        .expect("must get peer ids") as u32;

    let actual_incoming_connections = network
        .nodes()
        .get(&node_id)
        .map(|runner| {
            runner
                .reactor()
                .inner()
                .net
                .cfg
                .max_concurrent_incoming_connections
                - runner
                    .reactor()
                    .inner()
                    .net
                    .outgoing_manager
                    .max_concurrent_connections_semaphore
                    .available_permits() as u32
        })
        .expect("must get peer ids");

    assert_eq!(expected_number_of_permits_held, actual_incoming_connections);

    for peer in peers {
        let ban_peers = move |effect_builder: EffectBuilder<Event>| -> Effects<Event> {
            let mut effects = Effects::new();
            effects.extend(
                effect_builder
                    .announce_block_peer_with_justification(
                        peer,
                        BlocklistJustification::BanDueToDisconnectionPolicy,
                    )
                    .ignore(),
            );
            effects
        };

        network
            .process_injected_effect_on(&node_id, ban_peers)
            .await;

        network
            .crank_until(
                &node_id,
                rng,
                move |event: &Event| {
                    matches!(event, Event::Net(NetworkEvent::IncomingClosed { .. }))
                },
                Duration::from_secs(60),
            )
            .await
    }

    let (permits, max) = network
        .nodes()
        .get(&node_id)
        .map(|runner| {
            (
                runner
                    .reactor()
                    .inner()
                    .net
                    .outgoing_manager
                    .max_concurrent_connections_semaphore
                    .available_permits(),
                runner
                    .reactor()
                    .inner()
                    .net
                    .cfg
                    .max_concurrent_incoming_connections,
            )
        })
        .expect("must get peer ids");

    if !has_persistent_client {
        assert_eq!(permits as u32, max);
    } else {
        assert!(permits as u32 <= max);
    }
}

/// Checks whether or not a given network with potentially blocked nodes is completely connected.
fn disconnection_checks(
    blocklist: &HashSet<NodeId>,
    nodes: &HashMap<NodeId, Runner<ConditionCheckReactor<TestReactor>>>,
) -> bool {
    // Collect expected nodes.
    let expected: HashSet<_> = nodes
        .keys()
        .filter(|&node_id| !blocklist.contains(node_id))
        .copied()
        .collect();

    for (node_id, node) in nodes {
        let network_component = &node.reactor().inner().net;
        let peers: HashSet<_> = network_component.peers().into_keys().collect();
        let mut missing = expected.difference(&peers);

        if (expected.len() - 1) as u32 > network_component.cfg.max_concurrent_incoming_connections {
            if network_component
                .outgoing_manager
                .max_concurrent_connections_semaphore
                .available_permits()
                == 0
            {
                return match network_component.cfg.disconnection_policy {
                    DisconnectionPolicy::Disconnect | DisconnectionPolicy::Ban => {
                        (peers.len() as u32)
                            < network_component.cfg.max_concurrent_incoming_connections
                    }
                    DisconnectionPolicy::NoDisconnect => {
                        peers.len() as u32
                            == network_component.cfg.max_concurrent_incoming_connections
                    }
                };
            } else {
                return false;
            }
        } else {
            if let Some(first_missing) = missing.next() {
                // We only allow loopbacks to be missing.
                if first_missing != node_id {
                    return false;
                }
            }

            if missing.next().is_some() {
                // We have at least two missing, which cannot be.
                return false;
            }
        }
    }
    true
}

/// Checks whether or not a given network has at least one other node in it
fn network_started(net: &TestingNetwork<TestReactor>) -> bool {
    net.nodes()
        .iter()
        .map(|(_, runner)| runner.reactor().inner().net.peers())
        .all(|peers| !peers.is_empty())
}

/// Run a two-node network five times.
///
/// Ensures that network cleanup and basic networking works.
#[tokio::test]
async fn run_two_node_network_five_times() {
    let mut rng = crate::new_rng();

    // The networking port used by the tests for the root node.
    let first_node_port = testing::unused_port_on_localhost() + 1;

    init_logging();

    for i in 0..5 {
        info!("two-network test round {}", i);

        let mut net = TestingNetwork::new();

        let start = Instant::now();

        let cfg = Config::default().with_network_config(
            network::Config::default_local_net_first_node(first_node_port),
        );
        net.add_node_with_config(cfg, &mut rng).await.unwrap();

        let cfg = Config::default()
            .with_network_config(network::Config::default_local_net(first_node_port));
        net.add_node_with_config(cfg.clone(), &mut rng)
            .await
            .unwrap();
        let end = Instant::now();

        debug!(
            total_time_ms = (end - start).as_millis() as u64,
            "finished setting up networking nodes"
        );

        let timeout = Duration::from_secs(20);
        let blocklist = HashSet::new();
        net.settle_on(
            &mut rng,
            |nodes| network_is_complete(&blocklist, nodes),
            timeout,
        )
        .await;

        assert!(
            network_started(&net),
            "each node is connected to at least one other node"
        );

        let quiet_for = Duration::from_millis(25);
        let timeout = Duration::from_secs(2);
        net.settle(&mut rng, quiet_for, timeout).await;

        assert!(
            network_is_complete(&blocklist, net.nodes()),
            "network did not stay connected"
        );

        net.finalize().await;
    }
}

/// Sanity check that we can bind to a real network.
///
/// Very unlikely to ever fail on a real machine.
#[cfg(not(target_os = "macos"))]
#[tokio::test]
async fn bind_to_real_network_interface() {
    init_logging();

    let mut rng = crate::new_rng();

    let iface = pnet::datalink::interfaces()
        .into_iter()
        .find(|net| !net.ips.is_empty() && !net.ips.iter().any(|ip| ip.ip().is_loopback()))
        .expect("could not find a single networking interface that isn't localhost");

    let local_addr = iface
        .ips
        .into_iter()
        .next()
        .expect("found a interface with no ips")
        .ip();
    let port = testing::unused_port_on_localhost();

    let cfg =
        Config::default().with_network_config(network::Config::new((local_addr, port).into()));

    let mut net = TestingNetwork::<TestReactor>::new();
    net.add_node_with_config(cfg, &mut rng).await.unwrap();

    // The network should be fully connected.
    let timeout = Duration::from_secs(2);
    let blocklist = HashSet::new();
    net.settle_on(
        &mut rng,
        |nodes| network_is_complete(&blocklist, nodes),
        timeout,
    )
    .await;

    net.finalize().await;
}

/// Check that a network of varying sizes will connect all nodes properly.
#[tokio::test]
async fn check_varying_size_network_connects() {
    init_logging();

    let mut rng = crate::new_rng();

    // Try with a few predefined sets of network sizes.
    for &number_of_nodes in &[2u16, 3, 5, 9, 15] {
        let timeout = Duration::from_secs(3 * number_of_nodes as u64);

        let mut net = TestingNetwork::new();

        // Pick a random port in the higher ranges that is likely to be unused.
        let first_node_port = testing::unused_port_on_localhost();
        let cfg = Config::default().with_network_config(
            network::Config::default_local_net_first_node(first_node_port),
        );

        let _ = net.add_node_with_config(cfg, &mut rng).await.unwrap();
        let cfg = Config::default()
            .with_network_config(network::Config::default_local_net(first_node_port));

        for _ in 1..number_of_nodes {
            net.add_node_with_config(cfg.clone(), &mut rng)
                .await
                .unwrap();
        }

        // The network should be fully connected.
        let blocklist = HashSet::new();
        net.settle_on(
            &mut rng,
            |nodes| network_is_complete(&blocklist, nodes),
            timeout,
        )
        .await;

        let blocklist = HashSet::new();
        // This should not make a difference at all, but we're paranoid, so check again.
        assert!(
            network_is_complete(&blocklist, net.nodes()),
            "network did not stay connected after being settled"
        );

        // Now the network should have an appropriate number of peers.

        // This test will run multiple times, so ensure we cleanup all ports.
        net.finalize().await;
    }
}

/// Check that a network of varying sizes will connect all nodes properly.
#[tokio::test]
async fn ensure_peers_metric_is_correct() {
    init_logging();

    let mut rng = crate::new_rng();

    // Larger networks can potentially become more unreliable, so we try with small sizes only.
    for &number_of_nodes in &[2u16, 3, 5] {
        let timeout = Duration::from_secs(3 * number_of_nodes as u64);

        let mut net = TestingNetwork::new();

        // Pick a random port in the higher ranges that is likely to be unused.
        let first_node_port = testing::unused_port_on_localhost();

        let cfg = Config::default().with_network_config(
            network::Config::default_local_net_first_node(first_node_port),
        );

        let _ = net.add_node_with_config(cfg, &mut rng).await.unwrap();

        let cfg = Config::default()
            .with_network_config(network::Config::default_local_net(first_node_port));

        for _ in 1..number_of_nodes {
            net.add_node_with_config(cfg.clone(), &mut rng)
                .await
                .unwrap();
        }

        net.settle_on(
            &mut rng,
            |nodes: &Nodes<TestReactor>| {
                nodes.values().all(|runner| {
                    runner.reactor().inner().net.net_metrics.peers.get()
                        == number_of_nodes as i64 - 1
                })
            },
            timeout,
        )
        .await;

        net.finalize().await;
    }
}

#[tokio::test]
async fn check_disconnect_policy_triggers_on_saturation() {
    init_logging();

    let mut rng = crate::new_rng();

    // Try with a few predefined sets of network sizes.
    for &number_of_nodes in &[25u16] {
        let timeout = Duration::from_secs(3 * number_of_nodes as u64);

        let mut net = TestingNetwork::new();

        // Pick a random port in the higher ranges that is likely to be unused.
        let first_node_port = testing::unused_port_on_localhost();
        let cfg = Config::default().with_network_config(
            network::Config::default_local_net_first_node(first_node_port)
                .with_max_concurrent(5)
                .with_policy(DisconnectionPolicy::Disconnect),
        );

        let _ = net
            .add_node_with_config(cfg.clone(), &mut rng)
            .await
            .unwrap();

        let cfg = Config::default().with_network_config(
            network::Config::default_local_net(first_node_port).with_max_concurrent(5),
        );

        for _ in 1..number_of_nodes {
            net.add_node_with_config(cfg.clone(), &mut rng)
                .await
                .unwrap();
        }

        // The network should be fully connected.
        let blocklist = HashSet::new();
        net.settle_on(
            &mut rng,
            |nodes| disconnection_checks(&blocklist, nodes),
            timeout,
        )
        .await;

        let blocklist = HashSet::new();
        // This should not make a difference at all, but we're paranoid, so check again.
        assert!(
            disconnection_checks(&blocklist, net.nodes()),
            "network did not stay connected after being settled"
        );

        // Now the network should have an appropriate number of peers.

        // This test will run multiple times, so ensure we cleanup all ports.
        net.finalize().await;
    }
}

/// Describes the node's view of its connections to `peer`.
fn symmetry_of(net: &Network<Event, Message>, peer: &NodeId) -> &'static str {
    match net.connection_symmetries.get(peer) {
        None => "none",
        Some(ConnectionSymmetry::IncomingOnly { .. }) => "incoming-only",
        Some(ConnectionSymmetry::OutgoingOnly { .. }) => "outgoing-only",
        Some(ConnectionSymmetry::Symmetric { .. }) => "symmetric",
        Some(ConnectionSymmetry::Gone) => "gone",
    }
}

/// The network component of the node `id`.
fn net_of<'a>(
    nodes: &'a HashMap<NodeId, Runner<ConditionCheckReactor<TestReactor>>>,
    id: &NodeId,
) -> &'a Network<Event, Message> {
    &nodes[id].reactor().inner().net
}

/// When `net`'s current outgoing connection to `addr` was established, if it is connected.
fn outgoing_connected_since(net: &Network<Event, Message>, addr: &SocketAddr) -> Option<Instant> {
    match net
        .outgoing_manager
        .outgoing
        .get(addr)
        .map(|outgoing| &outgoing.state)
    {
        Some(OutgoingState::Connected { health, .. }) => Some(health.connected_since),
        _ => None,
    }
}

/// Number of incoming connection permits currently held on the node.
fn current_number_of_incoming_connections(net: &Network<Event, Message>) -> usize {
    net.outgoing_manager.number_of_incoming_readers()
}

async fn banning_outgoing_connections_with_and_without_persistent_client(is_persistent: bool) {
    const MOCK_PEERS: usize = 3;
    // The longest B can take to give up: the honeymoon before its first ping, then one timeout
    // per try.
    const GIVE_UP_WITHIN: Duration = Duration::from_secs(
        PING_INTERVAL.as_secs() + PING_TIMEOUT.as_secs() * (PING_RETRIES as u64 + 1) + 20,
    );

    init_logging();
    let mut rng = crate::new_rng();
    let mut net = TestingNetwork::<TestReactor>::new();

    // No policy-driven disconnects, so only `flush_peers` touches the connections.
    let first_node_port = testing::unused_port_on_localhost();
    let (node_a, _) = net
        .add_node_with_config(
            Config::default().with_network_config(
                network::Config::default_local_net_first_node(first_node_port)
                    .with_min_and_max_blocklist_duration(120, 120)
                    .with_policy(DisconnectionPolicy::NoDisconnect),
            ),
            &mut rng,
        )
        .await
        .unwrap();
    let (node_b, _) = net
        .add_node_with_config(
            Config::default().with_network_config(
                network::Config::default_local_net(first_node_port)
                    .with_min_and_max_blocklist_duration(120, 120)
                    .with_policy(DisconnectionPolicy::NoDisconnect),
            ),
            &mut rng,
        )
        .await
        .unwrap();

    net.settle_on(
        &mut rng,
        |nodes| symmetry_of(net_of(nodes, &node_a), &node_b) == "symmetric",
        Duration::from_secs(20),
    )
    .await;

    // Only known once the component has initialized.
    let node_a_addr = net_of(net.nodes(), &node_a)
        .context
        .public_addr()
        .expect("node A has no public address");
    let node_b_addr = net_of(net.nodes(), &node_b)
        .context
        .public_addr()
        .expect("node B has no public address");
    error!("MMMM node A: id {node_a}, public addr {node_a_addr}");
    error!("MMMM node B: id {node_b}, public addr {node_b_addr}");

    // Connect the mock peers while the reactors keep running.
    let mut mock_ids = Vec::new();
    let mut connecting = Vec::new();
    for i in 0..MOCK_PEERS {
        let mock = MockPeer::new().await;
        error!(
            "MMMM mock #{i} created: id {}, listen addr {}",
            mock.node_id(),
            mock.listen_addr()
        );
        mock_ids.push(mock.node_id());
        connecting.push(tokio::spawn(mock.connect::<Message>(node_a_addr)));
    }
    let persistent_mock = MockPeer::new().await.with_persistent(is_persistent);
    let persistent_id = persistent_mock.node_id();
    error!(
        "MMMM persistent mock created: id {persistent_id}, listen addr {}",
        persistent_mock.listen_addr()
    );
    let persistent_connecting = tokio::spawn(persistent_mock.connect::<Message>(node_a_addr));
    let peers: Vec<NodeId> = mock_ids
        .iter()
        .copied()
        .chain([persistent_id, node_b])
        .collect();

    net.settle_on(
        &mut rng,
        |nodes| {
            peers
                .iter()
                .all(|peer| symmetry_of(net_of(nodes, &node_a), peer) == "symmetric")
        },
        Duration::from_secs(20),
    )
    .await;
    let mut mocks: Vec<ConnectedMockPeer> = Vec::new();
    for handle in connecting {
        mocks.push(handle.await.expect("mock peer task panicked"));
    }
    let mut persistent = persistent_connecting
        .await
        .expect("persistent mock peer task panicked");
    for (i, mock) in mocks.iter().enumerate() {
        error!(
            "MMMM mock #{i} connected: id {}, listen addr {}, mock -> A from {:?} (A's incoming \
             peer addr), A -> mock from {:?} (A's outgoing)",
            mock.node_id(),
            mock.listen_addr(),
            mock.dialed_local_addr(),
            mock.accepted_remote_addr()
        );
    }
    error!(
        "MMMM persistent mock connected: id {persistent_id}, listen addr {}, mock -> A from {:?} \
         (A's incoming peer addr), A -> mock from {:?} (A's outgoing)",
        persistent.listen_addr(),
        persistent.dialed_local_addr(),
        persistent.accepted_remote_addr()
    );

    for mock in mocks.iter_mut().chain([&mut persistent]) {
        assert!(mock.dialed_is_open().await, "mock -> A should be open");
        assert!(mock.accepted_is_open().await, "A -> mock should be open");
    }
    let permits_before = current_number_of_incoming_connections(net_of(net.nodes(), &node_a));
    assert!(
        permits_before >= peers.len(),
        "expected at least one incoming permit per peer, got {permits_before}"
    );

    let b_to_a_since = outgoing_connected_since(net_of(net.nodes(), &node_b), &node_a_addr)
        .expect("B should be connected to A");

    // Ban every outgoing connection of A.
    error!("MMMM banning every outgoing connection of node A ({node_a})");
    let banned_at = Instant::now();
    // let runner = net.nodes_mut().get_mut(&node_a).unwrap();
    // let effects = runner.reactor_mut().inner_mut().flush_peers(&mut rng);
    // runner.process_injected_effects(|_| effects).await;
    check_permit_release(
        node_a,
        &mut rng,
        &mut net,
        is_persistent,
        Duration::from_secs(10),
    )
    .await;

    // Also wait for the persistent mock to have replaced its connection to A, and for A to have
    // processed the closing of the old one.
    net.settle_on(
        &mut rng,
        |nodes| {
            let a = net_of(nodes, &node_a);
            if is_persistent {
                a.outgoing_manager.connected_peers().next().is_none()
                    && persistent
                        .persistent_status()
                        .is_some_and(|status| status.reconnects >= 1)
                    && current_number_of_incoming_connections(a) <= 1
            } else {
                a.outgoing_manager.connected_peers().next().is_none()
                    && current_number_of_incoming_connections(a) == 0
            }
        },
        Duration::from_secs(20),
    )
    .await;

    error!("MMMM phase 1: node A has no outgoing connections left");
    // let status = persistent.persistent_status().unwrap();
    error!(
        "MMMM persistent mock {persistent_id} reconnected to A while banned:, A blocks \
         its address: {}, A's symmetry: {}",
        net_of(net.nodes(), &node_a)
            .outgoing_manager
            .is_blocked(persistent.listen_addr()),
        symmetry_of(net_of(net.nodes(), &node_a), &persistent_id)
    );
    assert!(
        net_of(net.nodes(), &node_a)
            .outgoing_manager
            .is_blocked(persistent.listen_addr()),
        "the persistent mock's address should be blocked on A"
    );
    if is_persistent {
        assert!(
            persistent.dialed_is_open().await,
            "A should have accepted the banned persistent mock's new connection"
        );
    } else {
        assert!(
            !persistent.dialed_is_open().await,
            "A should have accepted the banned persistent mock's new connection"
        );
    }
    assert!(
        !persistent.accepted_is_open().await,
        "A should not dial the banned persistent mock back"
    );
    let expected_number_of_readers = 0;
    // Phase 1, right after the ban: every peer still holds its incoming connection and permit.
    // Only the live sockets and the permits are asserted on. A's symmetry bookkeeping does not
    // reflect the surviving incoming connections, see `handle_outgoing_dropped`.
    assert_eq!(
        current_number_of_incoming_connections(net_of(net.nodes(), &node_a)),
        expected_number_of_readers,
        "banning outgoing connections must not have released any incoming permits"
    );
    for mock in &mut mocks {
        let id = mock.node_id();
        error!(
            "MMMM checking mock {id}: listen addr {}, A's incoming peer addr {:?}",
            mock.listen_addr(),
            mock.dialed_local_addr()
        );
        assert!(
            !mock.accepted_is_open().await,
            "A -> mock {id} should have been closed by the ban"
        );
        assert!(
            !(mock.dialed_is_open().await),
            "mock {id} -> A should still be open after the ban"
        );
    }
    assert_eq!(
        outgoing_connected_since(net_of(net.nodes(), &node_b), &node_a_addr),
        Some(b_to_a_since),
        "B should still be on its original connection to A right after the ban"
    );

    error!("MMMM phase 2: waiting for node B ({node_b}) to give up its connection to A");
    // Phase 2: wait for B to give up on its unanswered pings and replace its connection to A.
    net.settle_on(
        &mut rng,
        |nodes| {
            outgoing_connected_since(net_of(nodes, &node_b), &node_a_addr)
                .is_some_and(|since| since > b_to_a_since)
        },
        GIVE_UP_WITHIN,
    )
    .await;
    let reconnected_after = banned_at.elapsed();
    info!(?reconnected_after, "B replaced its connection to A");

    // A accepted B's new connection despite the ban, so B's slot is taken again, and the mocks
    // still hold theirs.
    assert_eq!(
        current_number_of_incoming_connections(net_of(net.nodes(), &node_a)),
        0,
        "A should hold the same number of incoming permits after B reconnected"
    );
    for mock in &mut mocks {
        let id = mock.node_id();
        error!(
            "MMMM checking mock {id}: listen addr {}, A's incoming peer addr {:?}",
            mock.listen_addr(),
            mock.dialed_local_addr()
        );
        assert!(
            !mock.dialed_is_open().await,
            "mock {id} -> A should outlive the ping timeout"
        );
        assert!(
            !mock.accepted_is_open().await,
            "A -> mock {id} should stay closed"
        );
    }
    // The persistent mock's second connection survives as well, and A still never dialed back.
    //let status = persistent.persistent_status().unwrap();
    error!("MMMM persistent mock {persistent_id} at the end");
    if is_persistent {
        assert!(
            persistent.dialed_is_open().await,
            "the persistent mock's new connection to A should still be open"
        );
    } else {
        assert!(
            !persistent.dialed_is_open().await,
            "the persistent mock's new connection to A should still be open"
        );
    }
    assert!(
        !persistent.accepted_is_open().await,
        "A should still not have dialed the persistent mock back"
    );

    //drop(persistent);
    error!("SSSS The test is over, giving some time for annealing");
    time::sleep(Duration::from_secs(10)).await;

    let current_number_of_readers = net
        .nodes()
        .get(&node_a)
        .map(|runner| {
            runner
                .reactor()
                .inner()
                .net
                .outgoing_manager
                .number_of_incoming_readers()
        })
        .expect("must get peer ids") as u32;

    assert_eq!(current_number_of_readers, 0);

    net.finalize().await;
}

/// Ensure that banning via the reactor causes incoming connections for the banned
/// peer id are also closed releasing resources.
#[tokio::test]
async fn banning_outgoing_connections_does_release_incoming_slots() {
    banning_outgoing_connections_with_and_without_persistent_client(false).await
}

/// Same test as above but we go one step further to ensure that a persistent client
/// that has been banned doesn't get to spawn message readers and hold onto a resource.
#[tokio::test]
async fn banning_connections_with_a_persistent_client_does_not_spawn_additional_message_readers() {
    banning_outgoing_connections_with_and_without_persistent_client(true).await
}

#[tokio::test]
async fn check_blocking_triggers_release_of_permit() {
    init_logging();

    let mut rng = crate::new_rng();

    // Try with a few predefined sets of network sizes.
    for &number_of_nodes in &[5] {
        let timeout = Duration::from_secs(3 * number_of_nodes as u64);

        let mut net = TestingNetwork::new();

        // Pick a random port in the higher ranges that is likely to be unused.
        let first_node_port = testing::unused_port_on_localhost();
        let cfg = Config::default().with_network_config(
            network::Config::default_local_net_first_node(first_node_port),
        );

        let (node_id_1, _) = net.add_node_with_config(cfg, &mut rng).await.unwrap();
        let cfg = Config::default()
            .with_network_config(network::Config::default_local_net(first_node_port));

        for _ in 1..number_of_nodes {
            net.add_node_with_config(cfg.clone(), &mut rng)
                .await
                .unwrap();
        }

        // The network should be fully connected.
        let blocklist = HashSet::new();
        net.settle_on(
            &mut rng,
            |nodes| network_is_complete(&blocklist, nodes),
            timeout,
        )
        .await;

        check_permit_release(node_id_1, &mut rng, &mut net, false, timeout).await;

        // This test will run multiple times, so ensure we cleanup all ports.
        net.finalize().await;
    }
}

async fn check_ping_counter_behavior(should_proc_tripwire: bool) {
    init_logging();

    let mut rng = crate::new_rng();

    // Try with a few predefined sets of network sizes.
    for &number_of_nodes in &[5] {
        let timeout = Duration::from_secs(3 * number_of_nodes as u64);

        let mut net = TestingNetwork::new();

        // Pick a random port in the higher ranges that is likely to be unused.
        let first_node_port = testing::unused_port_on_localhost();
        let cfg = Config::default().with_network_config(
            network::Config::default_local_net_first_node(first_node_port).with_ping_reset_duration(20),
        );

        let (node_id_1, _) = net.add_node_with_config(cfg, &mut rng).await.unwrap();
        let cfg = Config::default()
            .with_network_config(network::Config::default_local_net(first_node_port).with_ping_reset_duration(20));

        for _ in 1..number_of_nodes {
            net.add_node_with_config(cfg.clone(), &mut rng)
                .await
                .unwrap();
        }

        // The network should be fully connected.
        let blocklist = HashSet::new();
        net.settle_on(
            &mut rng,
            |nodes| network_is_complete(&blocklist, nodes),
            timeout,
        )
            .await;
        net
            .nodes()
            .get(&node_id_1)
            .map(|runner| {
                runner
                    .reactor()
                    .inner()
                    .net
                    .peers()
                    .into_keys()
                    .collect::<Vec<NodeId>>()
            })
            .expect("must get peer ids");

        let peers = net
            .nodes()
            .get(&node_id_1)
            .map(|runner| {
                runner
                    .reactor()
                    .inner()
                    .net
                    .peers()
                    .into_keys()
                    .collect::<Vec<NodeId>>()
            })
            .expect("must get peer ids");

        // This is how we currently derive pong limit
        let pong_limit = (1 + PING_RETRIES)  * 2;
        println!("{}", node_id_1);
        for peer in peers {
            for _ in 0..=(2 * pong_limit) {
                if !should_proc_tripwire {
                    time::sleep(Duration::from_millis(30)).await;
                }
                let tagged_timestamp = TaggedTimestamp::new(&mut rng, Instant::now());
                net
                    .nodes()
                    .get(&node_id_1)
                    .map(|runner| {
                        runner
                            .reactor()
                            .inner()
                            .net
                            .send_message(peer, Arc::new(NetMessage::Ping { nonce: tagged_timestamp.nonce() }), None)
                    })
                    .expect("must get peer ids");
            }
            // Did we send invalid pings too frequently to cause the protection
            // to kick in
            if should_proc_tripwire {
                net
                    .crank_until(
                        &peer,
                        &mut rng,
                        move |event: &Event| {
                            matches!(event, Event::Net(NetworkEvent::IncomingClosed { .. }))
                        },
                        Duration::from_secs(30),
                    )
                    .await
            } else {
                // The network should be fully connected.
                let blocklist = HashSet::new();
                net.settle_on(
                    &mut rng,
                    |nodes| network_is_complete(&blocklist, nodes),
                    timeout,
                )
                    .await;
            }
        }
        net.finalize().await;
    }
}


/// Check that invalid pings, received sparsely doesn't cause the ping protection to kick in.
#[tokio::test]
async fn check_invalid_ping_counter_resets() {
    check_ping_counter_behavior(false).await
}

/// Check that invalid pings sent too frequently causes a ban
#[tokio::test]
async fn check_invalid_ping_counter_doesnt_reset() {
    check_ping_counter_behavior(true).await
}