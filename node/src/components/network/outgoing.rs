//! Management of outgoing connections.
//!
//! This module implements outgoing connection management, decoupled from the underlying transport
//! or any higher-level level parts. It encapsulates the reconnection and blocklisting logic on the
//! `SocketAddr` level.
//!
//! # Basic structure
//!
//! Core of this module is the `OutgoingManager`, which supports the following functionality:
//!
//! * Handed a `SocketAddr`s via the `learn_addr` function, it will permanently maintain a
//!   connection to the given address, only giving up if retry thresholds are exceeded, after which
//!   it will be forgotten.
//! * `block_addr` and `redeem_addr` can be used to maintain a `SocketAddr`-keyed block list.
//! * `OutgoingManager` maintains an internal routing table. The `get_route` function can be used to
//!   retrieve a "route" (typically a `sync::channel` accepting network messages) to a remote peer
//!   by `NodeId`.
//!
//! # Requirements
//!
//! `OutgoingManager` is decoupled from the underlying protocol, all of its interactions are
//! performed through [`DialRequest`] and [`DialOutcome`]s. This frees the `OutgoingManager` from
//! having to worry about protocol specifics.
//!
//! Three conditions not expressed in code must be fulfilled for the `OutgoingManager` to function:
//!
//! * The `Dialer` is expected to produce `DialOutcomes` for every dial [`DialRequest::Dial`]
//!   eventually. These must be forwarded to the `OutgoingManager` via the `handle_dial_outcome`
//!   function.
//! * The `perform_housekeeping` method must be called periodically to give the `OutgoingManager` a
//!   chance to initiate reconnections and collect garbage.
//! * When a connection is dropped, the connection manager must be notified via
//!   `handle_connection_drop`.
//!
//! # Lifecycle
//!
//! The following chart illustrates the lifecycle of an outgoing connection.
//!
//! ```text
//!                   forget (after n tries)
//!          ┌────────────────────────────────────┐
//!          │                 learn              ▼
//!          │               ┌──────────────  unknown/forgotten
//!          │               │                (implicit state)
//!          │               │
//!          │               │                │
//!          │               │                │ block
//!          │               │                │
//!          │               │                │
//!          │               │                ▼
//!     ┌────┴────┐          │          ┌─────────┐
//!     │         │  fail    │    block │         │
//!     │ Waiting │◄───────┐ │   ┌─────►│ Blocked │◄──────────┐
//! ┌───┤         │        │ │   │      │         │           │
//! │   └────┬────┘        │ │   │      └────┬────┘           │
//! │ block  │             │ │   │           │                │
//! │        │ timeout     │ ▼   │           │ redeem,        │
//! │        │        ┌────┴─────┴───┐       │ block timeout  │
//! │        │        │              │       │                │
//! │        └───────►│  Connecting  │◄──────┘                │
//! │                 │              │                        │
//! │                 └─────┬────┬───┘                        │
//! │                       │ ▲  │                            │
//! │               success │ │  │ detect                     │
//! │                       │ │  │      ┌──────────┐          │
//! │ ┌───────────┐         │ │  │      │          │          │
//! │ │           │◄────────┘ │  │      │ Loopback │          │
//! │ │ Connected │           │  └─────►│          │          │
//! │ │           │ dropped/  │         └──────────┘          │
//! │ └─────┬─────┴───────────┘                               │
//! │       │       timeout                                   │
//! │       │ block                                           │
//! └───────┴─────────────────────────────────────────────────┘
//! ```
//!
//! # Timeouts/safety
//!
//! The `sweep` transition for connections usually does not happen during normal operations. Three
//! causes are typical for it:
//!
//! * A configured TCP timeout above [`OutgoingConfig::sweep_timeout`].
//! * Very slow responses from remote peers (similar to a Slowloris-attack)
//! * Faulty handling by the driver of the [`OutgoingManager`], i.e. the outside component.
//!
//! Should a dial attempt exceed a certain timeout, it is considered failed and put into the waiting
//! state again.
//!
//! If a conflict (multiple successful dial results) occurs, the more recent connection takes
//! precedence over the previous one. This prevents problems when a notification of a terminated
//! connection is overtaken by the new connection announcement.

use super::{
    blocklist::BlocklistJustification,
    config::DisconnectionPolicy,
    display_error,
    health::{ConnectionHealth, HealthCheckOutcome, HealthConfig, Nonce, TaggedTimestamp},
    NodeId,
};
use datasize::DataSize;
use num_rational::Ratio;
use prometheus::IntGauge;
use rand::{seq::IteratorRandom, Rng};
use std::{
    collections::{hash_map::Entry, HashMap, HashSet},
    error::Error,
    fmt::{self, Debug, Display, Formatter},
    mem,
    net::SocketAddr,
    ops::Mul,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::{watch, watch::Sender, Semaphore};
use tracing::{debug, error, error_span, field::Empty, info, trace, warn, Span};

/// An outgoing connection/address in various states.
#[derive(DataSize, Debug)]
pub struct Outgoing<H, E>
where
    H: DataSize,
    E: DataSize,
{
    /// Whether or not the address is unforgettable, see `learn_addr` for details.
    pub(super) is_unforgettable: bool,
    /// The current state the connection/address is in.
    pub(super) state: OutgoingState<H, E>,
}

/// Active state for a connection/address.
#[derive(DataSize, Debug)]
pub(crate) enum OutgoingState<H, E>
where
    H: DataSize,
    E: DataSize,
{
    /// The outgoing address has been known for the first time and we are currently connecting.
    Connecting {
        /// Number of attempts that failed, so far.
        failures_so_far: u8,
        /// Time when the connection attempt was instantiated.
        since: Instant,
    },
    /// The connection has failed at least one connection attempt and is waiting for a retry.
    Waiting {
        /// Number of attempts that failed, so far.
        failures_so_far: u8,
        /// The most recent connection error.
        ///
        /// If not given, the connection was put into a `Waiting` state due to a sweep timeout.
        error: Option<E>,
        /// The precise moment when the last connection attempt failed.
        last_failure: Instant,
    },
    /// An established outgoing connection.
    Connected {
        /// The peers remote ID.
        peer_id: NodeId,
        /// Handle to a communication channel that can be used to send data to the peer.
        ///
        /// Can be a channel to decouple sending, or even a direct connection handle.
        handle: H,
        /// Health of the connection.
        health: ConnectionHealth,
    },
    /// The address was blocked and will not be retried.
    Blocked {
        /// Since when the block took effect.
        since: Instant,
        /// The justification given for blocking.
        justification: BlocklistJustification,
        /// Until when the block took effect.
        until: Instant,
    },
    /// The address is owned by ourselves and will not be tried again.
    Loopback,
}

impl<H, E> Display for OutgoingState<H, E>
where
    H: DataSize,
    E: DataSize,
{
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            OutgoingState::Connecting {
                failures_so_far, ..
            } => {
                write!(f, "connecting({})", failures_so_far)
            }
            OutgoingState::Waiting {
                failures_so_far, ..
            } => write!(f, "waiting({})", failures_so_far),
            OutgoingState::Connected { .. } => write!(f, "connected"),
            OutgoingState::Blocked { .. } => write!(f, "blocked"),
            OutgoingState::Loopback => write!(f, "loopback"),
        }
    }
}

/// The result of dialing `SocketAddr`.
#[derive(Debug)]
pub enum DialOutcome<H, E> {
    /// A connection was successfully established.
    Successful {
        /// The address dialed.
        addr: SocketAddr,
        /// A handle to send data down the connection.
        handle: H,
        /// The remote peer's authenticated node ID.
        node_id: NodeId,
        /// The moment the connection was established.
        when: Instant,
    },
    /// The connection attempt failed.
    Failed {
        /// The address dialed.
        addr: SocketAddr,
        /// The error encountered while dialing.
        error: E,
        /// The moment the connection attempt failed.
        when: Instant,
    },
    /// The connection was aborted, because the remote peer turned out to be a loopback.
    Loopback {
        /// The address used to connect.
        addr: SocketAddr,
    },
}

impl<H, E> DialOutcome<H, E> {
    /// Retrieves the socket address from the `DialOutcome`.
    fn addr(&self) -> SocketAddr {
        match self {
            DialOutcome::Successful { addr, .. }
            | DialOutcome::Failed { addr, .. }
            | DialOutcome::Loopback { addr, .. } => *addr,
        }
    }
}

/// A request made for dialing.
#[derive(Clone, Debug)]
#[must_use]
pub(crate) enum DialRequest<H> {
    /// Attempt to connect to the outgoing socket address.
    ///
    /// For every time this request is emitted, there must be a corresponding call to
    /// `handle_dial_outcome` eventually.
    ///
    /// Any logging of connection issues should be done in the context of `span` for better log
    /// output.
    Dial { addr: SocketAddr, span: Span },

    /// Disconnects a potentially existing connection.
    ///
    /// Used when a peer has been blocked or should be disconnected for other reasons. Note that
    /// this request can immediately be followed by a connection request, as in the case of a ping
    /// timeout.
    Disconnect { handle: H, span: Span },

    /// Send a ping to a peer.
    SendPing {
        peer_id: NodeId,
        nonce: Nonce,
        span: Span,
    },
}

impl<H> Display for DialRequest<H>
where
    H: Display,
{
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            DialRequest::Dial { addr, .. } => {
                write!(f, "dial: {}", addr)
            }
            DialRequest::Disconnect { handle, .. } => {
                write!(f, "disconnect: {}", handle)
            }
            DialRequest::SendPing { peer_id, nonce, .. } => {
                write!(f, "ping[{}]: {}", nonce, peer_id)
            }
        }
    }
}

#[derive(DataSize, Debug, Clone)]
/// Connection settings for the outgoing connection manager.
pub struct OutgoingConfig {
    /// The maximum number of attempts before giving up and forgetting an address, if permitted.
    pub(crate) retry_attempts: u8,
    /// The basic time slot for exponential backoff when reconnecting.
    pub(crate) base_timeout: Duration,
    /// Time until an outgoing address is unblocked.
    pub(crate) unblock_after_min: Duration,
    pub(crate) unblock_after_max: Duration,
    /// Safety timeout, after which a connection is no longer expected to finish dialing.
    pub(crate) sweep_timeout: Duration,
    /// Health check configuration.
    pub(crate) health: HealthConfig,
    /// Represents the maximum number of concurrent unique incoming connections the
    /// node will service at a given time.
    pub(crate) max_concurrent_incoming_connections: u32,
}

impl OutgoingConfig {
    /// Calculates the backoff time.
    ///
    /// `failed_attempts` (n) is the number of previous attempts *before* the current failure (thus
    /// starting at 0). The backoff time will be double for each attempt.
    fn calc_backoff(&self, failed_attempts: u8) -> Duration {
        (1u32 << failed_attempts as u32) * self.base_timeout
    }
}

/// Manager of outbound connections.
///
/// See the module documentation for usage suggestions.
#[derive(DataSize, Debug)]
pub struct OutgoingManager<H, E>
where
    H: DataSize,
    E: DataSize,
{
    /// Outgoing connections subsystem configuration.
    pub(super) config: OutgoingConfig,
    /// Mapping of address to their current connection state.
    pub(super) outgoing: HashMap<SocketAddr, Outgoing<H, E>>,
    /// Semaphore for the max incoming concurrent connections.
    #[data_size(skip)]
    pub(super) max_concurrent_connections_semaphore: Arc<Semaphore>,
    /// Routing table.
    ///
    /// Contains a mapping from node IDs to connected socket addresses. A missing entry means that
    /// the destination is not connected.
    routes: HashMap<NodeId, SocketAddr>,
    blocked_addrs_to_node_id: HashMap<SocketAddr, NodeId>,
    blocked_ids: HashSet<NodeId>,
    #[data_size(skip)]
    incoming_reader_manager: HashMap<NodeId, Vec<watch::Sender<()>>>,

    /// A set of outgoing metrics.
    #[data_size(skip)]
    metrics: OutgoingMetrics,
}

/// A set of metrics used by the outgoing component.
#[derive(Clone, Debug)]
pub(super) struct OutgoingMetrics {
    /// Number of outgoing connections in connecting state.
    pub(super) out_state_connecting: IntGauge,
    /// Number of outgoing connections in waiting state.
    pub(super) out_state_waiting: IntGauge,
    /// Number of outgoing connections in connected state.
    pub(super) out_state_connected: IntGauge,
    /// Number of outgoing connections in blocked state.
    pub(super) out_state_blocked: IntGauge,
    /// Number of outgoing connections in loopback state.
    pub(super) out_state_loopback: IntGauge,
}

// Note: We only implement `Default` here for use in testing with `OutgoingManager::new`.
#[cfg(test)]
impl Default for OutgoingMetrics {
    fn default() -> Self {
        Self {
            out_state_connecting: IntGauge::new(
                "out_state_connecting",
                "internal out_state_connecting",
            )
            .unwrap(),
            out_state_waiting: IntGauge::new("out_state_waiting", "internal out_state_waiting")
                .unwrap(),
            out_state_connected: IntGauge::new(
                "out_state_connected",
                "internal out_state_connected",
            )
            .unwrap(),
            out_state_blocked: IntGauge::new("out_state_blocked", "internal out_state_blocked")
                .unwrap(),
            out_state_loopback: IntGauge::new("out_state_loopback", "internal loopback").unwrap(),
        }
    }
}

impl<H, E> OutgoingManager<H, E>
where
    H: DataSize,
    E: DataSize,
{
    /// Creates a new outgoing manager with a set of metrics that is not connected to any registry.
    #[cfg(test)]
    #[inline]
    pub(super) fn new(config: OutgoingConfig) -> Self {
        Self::with_metrics(config, Default::default())
    }

    /// Creates a new outgoing manager with an already existing set of metrics.
    pub(super) fn with_metrics(config: OutgoingConfig, metrics: OutgoingMetrics) -> Self {
        let max_incoming = if config.max_concurrent_incoming_connections == 0 {
            Arc::new(Semaphore::new(Semaphore::MAX_PERMITS))
        } else {
            Arc::new(Semaphore::new(
                config.max_concurrent_incoming_connections as usize,
            ))
        };

        Self {
            config,
            outgoing: Default::default(),
            routes: Default::default(),
            blocked_addrs_to_node_id: Default::default(),
            blocked_ids: Default::default(),
            incoming_reader_manager: Default::default(),
            metrics,
            max_concurrent_connections_semaphore: max_incoming,
        }
    }

    /// Insert a new incoming connection
    pub(crate) fn insert_new_incoming_connection(
        &mut self,
        node_id: NodeId,
        sender: watch::Sender<()>,
    ) {
        println!("Inserting new for {node_id}");
        match self.incoming_reader_manager.entry(node_id) {
            Entry::Vacant(vacant) => {
                vacant.insert(vec![sender]);
            }
            Entry::Occupied(occupied) => {
                occupied.into_mut().push(sender);
            }
        }
    }

    pub(crate) fn remove_and_drop_incoming_connection(&mut self, node_id: NodeId) {
        let sender = self.incoming_reader_manager.remove(&node_id);
        if let Some(sender) = sender {
            info!("dropping sender vector for {node_id} {:?}", sender);
            drop(sender);
        } else {
            info!("no entry for {node_id}")
        }
    }

    /// Returns a reference to the internal metrics.
    #[cfg(test)]
    fn metrics(&self) -> &OutgoingMetrics {
        &self.metrics
    }

    #[cfg(test)]
    pub(crate) fn blocked_ids(&self) -> HashSet<NodeId> {
        self.blocked_ids.clone()
    }
}

/// Creates a logging span for a specific connection.
#[inline]
fn make_span<H, E>(addr: SocketAddr, outgoing: Option<&Outgoing<H, E>>) -> Span
where
    H: DataSize,
    E: DataSize,
{
    // Note: The jury is still out on whether we want to create a single span per connection and
    // cache it, or create a new one (with the same connection ID) each time this is called. The
    // advantage of the former is external tools have it easier correlating all related
    // information, while the drawback is not being able to change the parent span link, which
    // might be awkward.

    if let Some(outgoing) = outgoing {
        match outgoing.state {
            OutgoingState::Connected { peer_id, .. } => {
                error_span!("outgoing", %addr, state=%outgoing.state, %peer_id, consensus_key=Empty)
            }
            _ => {
                error_span!("outgoing", %addr, state=%outgoing.state, peer_id=Empty, consensus_key=Empty)
            }
        }
    } else {
        error_span!("outgoing", %addr, state = "-")
    }
}

impl<H, E> OutgoingManager<H, E>
where
    H: DataSize + Clone,
    E: DataSize + Error,
{
    /// Changes the state of an outgoing connection.
    ///
    /// Will trigger an update of the routing table if necessary. Does not emit any other
    /// side-effects.
    ///
    /// Returns the new state, as well as any residual handle.
    fn change_outgoing_state(
        &mut self,
        addr: SocketAddr,
        mut new_state: OutgoingState<H, E>,
    ) -> (&mut Outgoing<H, E>, Option<H>) {
        let (prev_state, new_outgoing) = match self.outgoing.entry(addr) {
            Entry::Vacant(vacant) => {
                let inserted = vacant.insert(Outgoing {
                    state: new_state,
                    is_unforgettable: false,
                });

                (None, inserted)
            }

            Entry::Occupied(occupied) => {
                let prev = occupied.into_mut();

                mem::swap(&mut prev.state, &mut new_state);

                // `new_state` and `prev.state` are swapped now.
                (Some(new_state), prev)
            }
        };

        // Update the routing table.
        match (&prev_state, &new_outgoing.state) {
            (Some(OutgoingState::Connected { .. }), OutgoingState::Connected { .. }) => {
                trace!("route unchanged, already connected");
            }
            (Some(OutgoingState::Connected { peer_id, .. }), OutgoingState::Blocked { .. }) => {
                info!(%peer_id, "blocked route added");
                let addr = self.routes.remove(peer_id);
                if let Some(addr) = addr {
                    self.blocked_addrs_to_node_id.insert(addr, *peer_id);
                    self.blocked_ids.insert(*peer_id);
                };
            }
            // Dropping from connected to any other state requires clearing the route.
            (Some(OutgoingState::Connected { peer_id, .. }), _) => {
                debug!(%peer_id, "route removed");
                self.routes.remove(peer_id);
            }

            // Otherwise we have established a new route.
            (_, OutgoingState::Connected { peer_id, .. }) => {
                debug!(%peer_id, "route added");
                self.routes.insert(*peer_id, addr);
            }

            _ => {
                trace!("route unchanged");
            }
        }

        // Update the metrics, decreasing the count of the state that was left, while increasing
        // the new state. Note that this will lead to a non-atomic dec/inc if the previous state
        // was the same as before.
        match prev_state {
            Some(OutgoingState::Blocked { .. }) => self.metrics.out_state_blocked.dec(),
            Some(OutgoingState::Connected { .. }) => self.metrics.out_state_connected.dec(),
            Some(OutgoingState::Connecting { .. }) => self.metrics.out_state_connecting.dec(),
            Some(OutgoingState::Loopback) => self.metrics.out_state_loopback.dec(),
            Some(OutgoingState::Waiting { .. }) => self.metrics.out_state_waiting.dec(),
            None => {
                // Nothing to do, there was no previous state.
            }
        }

        match new_outgoing.state {
            OutgoingState::Blocked { .. } => self.metrics.out_state_blocked.inc(),
            OutgoingState::Connected { .. } => self.metrics.out_state_connected.inc(),
            OutgoingState::Connecting { .. } => self.metrics.out_state_connecting.inc(),
            OutgoingState::Loopback => self.metrics.out_state_loopback.inc(),
            OutgoingState::Waiting { .. } => self.metrics.out_state_waiting.inc(),
        }

        // Finally, deconstruct the previous state in case we need to preserve the handle.
        let handle = if let Some(OutgoingState::Connected { handle, .. }) = prev_state {
            Some(handle)
        } else {
            None
        };

        (new_outgoing, handle)
    }

    /// Retrieves the address by peer.
    pub(crate) fn get_addr(&self, peer_id: NodeId) -> Option<SocketAddr> {
        self.routes.get(&peer_id).copied()
    }

    /// Retrieves a handle to a peer.
    ///
    /// Primary function to send data to peers; clients retrieve a handle to it which can then
    /// be used to send data.
    pub(crate) fn get_route(&self, peer_id: NodeId) -> Option<&H> {
        let outgoing = self.outgoing.get(self.routes.get(&peer_id)?)?;

        if let OutgoingState::Connected { ref handle, .. } = outgoing.state {
            Some(handle)
        } else {
            None
        }
    }

    /// Iterates over all connected peer IDs.
    pub(crate) fn connected_peers(&'_ self) -> impl Iterator<Item = NodeId> + '_ {
        self.routes.keys().copied()
    }

    /// Notify about a potentially new address that has been discovered.
    ///
    /// Immediately triggers the connection process to said address if it was not known before.
    ///
    /// A connection marked `unforgettable` will never be evicted but reset instead when it exceeds
    /// the retry limit.
    pub(crate) fn learn_addr(
        &mut self,
        addr: SocketAddr,
        unforgettable: bool,
        now: Instant,
    ) -> Option<DialRequest<H>> {
        let span = make_span(addr, self.outgoing.get(&addr));
        span.clone()
            .in_scope(move || match self.outgoing.entry(addr) {
                Entry::Occupied(_) => {
                    trace!("ignoring already known address");
                    None
                }
                Entry::Vacant(_vacant) => {
                    info!("connecting to newly learned address");
                    let (outgoing, _) = self.change_outgoing_state(
                        addr,
                        OutgoingState::Connecting {
                            failures_so_far: 0,
                            since: now,
                        },
                    );
                    if outgoing.is_unforgettable != unforgettable {
                        outgoing.is_unforgettable = unforgettable;
                        debug!(unforgettable, "marked");
                    }
                    Some(DialRequest::Dial { addr, span })
                }
            })
    }

    pub(crate) fn block_addr<R: Rng>(
        &mut self,
        addr: SocketAddr,
        now: Instant,
        justification: BlocklistJustification,
        rng: &mut R,
    ) -> Option<DialRequest<H>> {
        let span = make_span(addr, self.outgoing.get(&addr));
        // The peer ID is only known while connected.
        let peer_id = self
            .outgoing
            .get(&addr)
            .and_then(|outgoing| match outgoing.state {
                OutgoingState::Connected { peer_id, .. } => Some(peer_id),
                _ => None,
            });
        span.clone().in_scope(move || {
            let request = match self.outgoing.entry(addr) {
                Entry::Vacant(_vacant) => {
                    info!("unknown address blocked");
                    let until = self.calculate_block_until(now, rng);
                    log_ban(peer_id, addr, until - now, &justification);
                    self.change_outgoing_state(
                        addr,
                        OutgoingState::Blocked {
                            since: now,
                            justification,
                            until,
                        },
                    );
                    None
                }
                Entry::Occupied(occupied) => match occupied.get().state {
                    OutgoingState::Blocked { .. } => {
                        debug!("address already blocked");
                        None
                    }
                    OutgoingState::Loopback => {
                        warn!("loopback address block ignored");
                        None
                    }
                    OutgoingState::Connected { ref handle, .. } => {
                        info!("connected address blocked, disconnecting");
                        let handle = handle.clone();
                        let until = self.calculate_block_until(now, rng);
                        log_ban(peer_id, addr, until - now, &justification);
                        self.change_outgoing_state(
                            addr,
                            OutgoingState::Blocked {
                                since: now,
                                justification,
                                until,
                            },
                        );
                        Some(DialRequest::Disconnect { span, handle })
                    }
                    OutgoingState::Waiting { .. } | OutgoingState::Connecting { .. } => {
                        let until = self.calculate_block_until(now, rng);
                        info!("address blocked");
                        log_ban(peer_id, addr, until - now, &justification);
                        self.change_outgoing_state(
                            addr,
                            OutgoingState::Blocked {
                                since: now,
                                justification,
                                until,
                            },
                        );
                        None
                    }
                },
            };

            // Drop any incoming connections as well
            if let Some(peer_id) = peer_id {
                error!("Dropping incoming connection as part of ban");
                self.remove_and_drop_incoming_connection(peer_id)
            };
            request
        })
    }

    /// Checks if an address is blocked.
    #[cfg(test)]
    pub(crate) fn is_blocked(&self, addr: SocketAddr) -> bool {
        match self.outgoing.get(&addr) {
            Some(outgoing) => matches!(outgoing.state, OutgoingState::Blocked { .. }),
            None => false,
        }
    }

    #[cfg(test)]
    pub(crate) fn number_of_incoming_readers(&self) -> usize {
        self.incoming_reader_manager
            .values()
            .map(|sender_list| sender_list.len())
            .sum::<usize>()
    }

    /// Checks if a node id is blocked.
    pub(crate) fn is_blocked_node_id(&self, node_id: NodeId) -> bool {
        self.blocked_ids.contains(&node_id)
    }

    /// Removes an address from the block list.
    ///
    /// Does nothing if the address was not blocked.
    // This function is currently not in use by `network` itself.
    #[allow(dead_code)]
    pub(crate) fn redeem_addr(&mut self, addr: SocketAddr, now: Instant) -> Option<DialRequest<H>> {
        let span = make_span(addr, self.outgoing.get(&addr));
        span.clone()
            .in_scope(move || match self.outgoing.entry(addr) {
                Entry::Vacant(_) => {
                    debug!("unknown address redeemed");
                    None
                }
                Entry::Occupied(occupied) => match occupied.get().state {
                    OutgoingState::Blocked { .. } => {
                        self.change_outgoing_state(
                            addr,
                            OutgoingState::Connecting {
                                failures_so_far: 0,
                                since: now,
                            },
                        );
                        Some(DialRequest::Dial { addr, span })
                    }
                    _ => {
                        debug!("address redemption ignored, not blocked");
                        None
                    }
                },
            })
    }

    /// Records a pong being received.
    pub(super) fn record_pong(&mut self, peer_id: NodeId, pong: TaggedTimestamp) -> bool {
        let addr = if let Some(addr) = self.routes.get(&peer_id) {
            *addr
        } else {
            debug!(%peer_id, nonce=%pong.nonce(), "ignoring pong received from peer without route");
            return false;
        };

        if let Some(outgoing) = self.outgoing.get_mut(&addr) {
            if let OutgoingState::Connected { ref mut health, .. } = outgoing.state {
                health.record_pong(&self.config.health, pong)
            } else {
                debug!(%peer_id, nonce=%pong.nonce(), "ignoring pong received from peer that is not in connected state");
                false
            }
        } else {
            debug!(%peer_id, nonce=%pong.nonce(), "ignoring pong received from peer without route");
            false
        }
    }

    /// Performs housekeeping like reconnection or unblocking peers.
    ///
    /// This function must periodically be called. A good interval is every second.
    pub(super) fn perform_housekeeping<R: Rng>(
        &mut self,
        rng: &mut R,
        now: Instant,
    ) -> Vec<DialRequest<H>> {
        let mut to_forget = Vec::new();
        let mut to_fail = Vec::new();
        let mut to_ping_timeout = Vec::new();
        let mut to_reconnect = Vec::new();
        let mut to_ping = Vec::new();
        let mut to_block = Vec::new();
        let mut to_disconnect_exclusion = HashSet::new();
        let has_maxed_incoming_connections = self
            .max_concurrent_connections_semaphore
            .available_permits()
            == 0;
        let disconnection_number = {
            let ratio = Ratio::new(20u32, 100);
            let number = Ratio::new(self.config.max_concurrent_incoming_connections, 1).mul(ratio);
            number.to_integer() as usize
        };

        for (&addr, outgoing) in &mut self.outgoing {
            // Note: `Span::in_scope` is no longer serviceable here due to borrow limitations.
            let _span_guard = make_span(addr, Some(outgoing)).entered();

            match outgoing.state {
                // Decide whether to attempt reconnecting a failed-waiting address.
                OutgoingState::Waiting {
                    failures_so_far,
                    last_failure,
                    ..
                } => {
                    if failures_so_far > self.config.retry_attempts {
                        if outgoing.is_unforgettable {
                            // Unforgettable addresses simply have their timer reset.
                            info!("unforgettable address reset");

                            to_reconnect.push((addr, 0));
                            to_disconnect_exclusion.insert(addr);
                        } else {
                            // Address had too many attempts at reconnection, we will forget
                            // it after exiting this closure.
                            to_forget.push(addr);
                            to_disconnect_exclusion.insert(addr);
                            info!("address forgotten");
                        }
                    } else {
                        // The address has not exceeded the limit, so check if it is due.
                        let due = last_failure + self.config.calc_backoff(failures_so_far);
                        if now >= due {
                            debug!(attempts = failures_so_far, "address reconnecting");

                            to_reconnect.push((addr, failures_so_far));
                            to_disconnect_exclusion.insert(addr);
                        }
                    }
                }

                OutgoingState::Blocked { until, .. } => {
                    if now >= until {
                        info!("address unblocked");
                        to_reconnect.push((addr, 0));
                        if let Some(peer_id) = self.blocked_addrs_to_node_id.remove(&addr) {
                            println!("unblocking peer id {}", peer_id);
                            self.blocked_ids.remove(&peer_id);
                        }
                        to_disconnect_exclusion.insert(addr);
                    }
                }

                OutgoingState::Connecting {
                    since,
                    failures_so_far,
                } => {
                    let timeout = since + self.config.sweep_timeout;
                    if now >= timeout {
                        // The outer component has not called us with a `DialOutcome` in a
                        // reasonable amount of time. This should happen very rarely, ideally
                        // never.
                        warn!("address timed out connecting, was swept");

                        // Count the timeout as a failure against the connection.
                        to_fail.push((addr, failures_so_far + 1));
                        to_disconnect_exclusion.insert(addr);
                    }
                }
                OutgoingState::Connected {
                    peer_id,
                    ref mut health,
                    ..
                } => {
                    if self.blocked_ids.contains(&peer_id) {
                        to_block.push(addr)
                    } else {
                        // Check if we need to send a ping, or give up and disconnect.
                        let health_outcome = health.update_health(rng, &self.config.health, now);

                        match health_outcome {
                            HealthCheckOutcome::DoNothing => {
                                // Nothing to do.
                            }
                            HealthCheckOutcome::SendPing(nonce) => {
                                trace!(%nonce, "sending ping");
                                to_ping.push((peer_id, addr, nonce));
                                to_disconnect_exclusion.insert(addr);
                            }
                            HealthCheckOutcome::GiveUp => {
                                info!("disconnecting after ping retries were exhausted");
                                error!(
                                "QQQQ dropping outgoing connection to {}, {} due to insufficient ping/pong activity",
                                peer_id, addr
                            );
                                to_ping_timeout.push(addr);
                                to_disconnect_exclusion.insert(addr);
                            }
                        }
                    }
                }
                OutgoingState::Loopback => {
                    // Entry is ignored. Not outputting any `trace` because this is log spam even at
                    // the `trace` level.
                    to_disconnect_exclusion.insert(addr);
                }
            }
        }

        let to_disconnect = self
            .outgoing
            .keys()
            .copied()
            .filter(|addr| {
                !to_disconnect_exclusion.contains(addr) && has_maxed_incoming_connections
            })
            .choose_multiple(rng, disconnection_number);

        // Remove all addresses marked for forgetting.
        for addr in to_forget {
            self.outgoing.remove(&addr);
        }

        // Fail connections that are taking way too long to connect.
        for (addr, failures_so_far) in to_fail {
            let span = make_span(addr, self.outgoing.get(&addr));

            span.in_scope(|| {
                self.change_outgoing_state(
                    addr,
                    OutgoingState::Waiting {
                        failures_so_far,
                        error: None,
                        last_failure: now,
                    },
                )
            });
        }

        let mut dial_requests = Vec::new();

        // Request disconnection from failed pings.
        for addr in to_ping_timeout {
            let span = make_span(addr, self.outgoing.get(&addr));

            let (_, opt_handle) = span.clone().in_scope(|| {
                self.change_outgoing_state(
                    addr,
                    OutgoingState::Connecting {
                        failures_so_far: 0,
                        since: now,
                    },
                )
            });

            if let Some(handle) = opt_handle {
                dial_requests.push(DialRequest::Disconnect {
                    handle,
                    span: span.clone(),
                });
            } else {
                error!("did not expect connection under ping timeout to not have a residual connection handle. this is a bug");
            }
            dial_requests.push(DialRequest::Dial { addr, span });
        }

        // Reconnect others.
        dial_requests.extend(to_reconnect.into_iter().map(|(addr, failures_so_far)| {
            let span = make_span(addr, self.outgoing.get(&addr));

            span.clone().in_scope(|| {
                self.change_outgoing_state(
                    addr,
                    OutgoingState::Connecting {
                        failures_so_far,
                        since: now,
                    },
                )
            });

            DialRequest::Dial { addr, span }
        }));

        for addr in to_block {
            dial_requests.extend(self.block_addr(
                addr,
                Instant::now(),
                BlocklistJustification::BanDueToDisconnectionPolicy,
                rng,
            ))
        }

        // Finally, schedule pings.
        dial_requests.extend(to_ping.into_iter().map(|(peer_id, addr, nonce)| {
            let span = make_span(addr, self.outgoing.get(&addr));
            DialRequest::SendPing {
                peer_id,
                nonce,
                span,
            }
        }));

        dial_requests
    }

    /// Handles the outcome of a dialing attempt.
    ///
    /// Note that reconnects will earliest happen on the next `perform_housekeeping` call.
    pub(crate) fn handle_dial_outcome(
        &mut self,
        dial_outcome: DialOutcome<H, E>,
    ) -> Option<DialRequest<H>> {
        let addr = dial_outcome.addr();
        let span = make_span(addr, self.outgoing.get(&addr));

        span.clone().in_scope(move || match dial_outcome {
            DialOutcome::Successful {
                addr,
                handle,
                node_id,
                when
            } => {
                info!("established outgoing connection");

                if let Some(Outgoing{
                    state: OutgoingState::Blocked { .. }, ..
                }) = self.outgoing.get(&addr) {
                    // If we connected to a blocked address, do not go into connected, but stay
                    // blocked instead.
                    Some(DialRequest::Disconnect{
                        handle, span
                    })
                } else {
                    // Otherwise, just record the connected state.
                    self.change_outgoing_state(
                        addr,
                        OutgoingState::Connected {
                            peer_id: node_id,
                            handle,
                            health: ConnectionHealth::new(when),
                        },
                    );
                    None
                }
            }

            DialOutcome::Failed { addr, error, when } => {
                info!(err = display_error(&error), "outgoing connection failed");

                if let Some(outgoing) = self.outgoing.get(&addr) {
                    match outgoing.state {
                        OutgoingState::Connecting { failures_so_far,.. } => {
                            self.change_outgoing_state(
                                addr,
                                OutgoingState::Waiting {
                                    failures_so_far: failures_so_far + 1,
                                    error: Some(error),
                                    last_failure: when,
                                },
                            );
                            None
                        }
                        OutgoingState::Blocked { .. } => {
                            debug!("failed dial outcome after block ignored");

                            // We do not set the connection to "waiting" if an out-of-order failed
                            // connection arrives, but continue to honor the blocking.
                            None
                        }
                        OutgoingState::Waiting { .. } |
                        OutgoingState::Connected { .. } |
                        OutgoingState::Loopback => {
                            warn!(
                                "processing dial outcome on a connection that was not marked as connecting or blocked"
                            );

                            None
                        }
                    }
                } else {
                    warn!("processing dial outcome non-existent connection");

                    // If the connection does not exist, do not introduce it!
                    None
                }
            }
            DialOutcome::Loopback { addr } => {
                info!("found loopback address");
                self.change_outgoing_state(addr, OutgoingState::Loopback);
                None
            }
        })
    }

    /// Notifies the connection manager about a dropped connection.
    ///
    /// This will usually result in an immediate reconnection.
    pub(crate) fn handle_connection_drop(
        &mut self,
        addr: SocketAddr,
        now: Instant,
    ) -> Option<DialRequest<H>> {
        let span = make_span(addr, self.outgoing.get(&addr));

        span.clone().in_scope(move || {
            if let Some(outgoing) = self.outgoing.get(&addr) {
                match outgoing.state {
                    OutgoingState::Waiting { .. }
                    | OutgoingState::Loopback
                    | OutgoingState::Connecting { .. } => {
                        // We should, under normal circumstances, not receive drop notifications for
                        // any of these. Connection failures are handled by the dialer.
                        warn!("unexpected drop notification");
                        None
                    }
                    OutgoingState::Connected { .. } => {
                        // Drop the handle, immediately initiate a reconnection.
                        self.change_outgoing_state(
                            addr,
                            OutgoingState::Connecting {
                                failures_so_far: 0,
                                since: now,
                            },
                        );
                        Some(DialRequest::Dial { addr, span })
                    }
                    OutgoingState::Blocked { .. } => {
                        // Blocked addresses ignore connection drops.
                        debug!("received drop notification for blocked connection");
                        None
                    }
                }
            } else {
                warn!("received connection drop notification for unknown connection");
                None
            }
        })
    }

    fn calculate_block_until<R: Rng>(&self, now: Instant, rng: &mut R) -> Instant {
        let min = self.config.unblock_after_min;
        let max = self.config.unblock_after_max;
        if min == max {
            return now + min;
        }
        let block_duration = rng.gen_range(min..=max);
        now + block_duration
    }
}

/// Logs a newly applied ban, along with how long it will last.
fn log_ban(
    peer_id: Option<NodeId>,
    addr: SocketAddr,
    duration: Duration,
    justification: &BlocklistJustification,
) {
    match peer_id {
        Some(peer_id) => error!(
            "GGGG banning {}, {} for {:?}: {}",
            peer_id, addr, duration, justification
        ),
        None => error!(
            "GGGG banning unknown peer at {} for {:?}: {}",
            addr, duration, justification
        ),
    }
}

#[cfg(test)]
mod tests {
    use std::{net::SocketAddr, time::Duration};

    use assert_matches::assert_matches;
    use datasize::DataSize;
    use rand::Rng;
    use thiserror::Error;

    use super::{DialOutcome, DialRequest, NodeId, OutgoingConfig, OutgoingManager};
    use crate::{
        components::network::{
            blocklist::BlocklistJustification,
            health::{HealthConfig, TaggedTimestamp},
        },
        testing::{init_logging, test_clock::TestClock},
    };

    /// Error for test dialer.
    ///
    /// Tracks a configurable id for the error.
    #[derive(DataSize, Debug, Error)]
    #[error("test dialer error({})", id)]
    struct TestDialerError {
        id: u32,
    }

    /// Setup an outgoing configuration for testing.
    fn test_config() -> OutgoingConfig {
        OutgoingConfig {
            retry_attempts: 3,
            base_timeout: Duration::from_secs(1),
            unblock_after_min: Duration::from_secs(60),
            unblock_after_max: Duration::from_secs(60),
            sweep_timeout: Duration::from_secs(45),
            health: HealthConfig::test_config(),
            max_concurrent_incoming_connections: 300,
        }
    }

    /// Setup an outgoing configuration for testing.
    fn config_variant_unblock() -> OutgoingConfig {
        OutgoingConfig {
            retry_attempts: 3,
            base_timeout: Duration::from_secs(1),
            unblock_after_min: Duration::from_secs(60),
            unblock_after_max: Duration::from_secs(80),
            sweep_timeout: Duration::from_secs(45),
            health: HealthConfig::test_config(),
            max_concurrent_incoming_connections: 300,
        }
    }

    /// Helper function that checks if a given dial request actually dials the expected address.
    fn dials<'a, H, T>(expected: SocketAddr, requests: T) -> bool
    where
        T: IntoIterator<Item = &'a DialRequest<H>> + 'a,
        H: 'a,
    {
        for req in requests.into_iter() {
            if let DialRequest::Dial { addr, .. } = req {
                if *addr == expected {
                    return true;
                }
            }
        }

        false
    }

    /// Helper function that checks if a given dial request actually disconnects the expected
    /// address.
    fn disconnects<'a, H, T>(expected: H, requests: T) -> bool
    where
        T: IntoIterator<Item = &'a DialRequest<H>> + 'a,
        H: 'a + PartialEq,
    {
        for req in requests.into_iter() {
            if let DialRequest::Disconnect { handle, .. } = req {
                if *handle == expected {
                    return true;
                }
            }
        }

        false
    }

    #[test]
    fn successful_lifecycle() {
        init_logging();

        let mut rng = crate::new_rng();
        let mut clock = TestClock::new();

        let addr_a: SocketAddr = "1.2.3.4:1234".parse().unwrap();
        let id_a = NodeId::random(&mut rng);

        let mut manager = OutgoingManager::<u32, TestDialerError>::new(test_config());

        // We begin by learning a single, regular address, triggering a dial request.
        assert!(dials(
            addr_a,
            &manager.learn_addr(addr_a, false, clock.now())
        ));
        assert_eq!(manager.metrics().out_state_connecting.get(), 1);

        // Our first connection attempt fails. The connection should now be in waiting state, but
        // not reconnect, since the minimum delay is 2 seconds (2*base_timeout).
        assert!(manager
            .handle_dial_outcome(DialOutcome::Failed {
                addr: addr_a,
                error: TestDialerError { id: 1 },
                when: clock.now(),
            },)
            .is_none());
        assert_eq!(manager.metrics().out_state_connecting.get(), 0);
        assert_eq!(manager.metrics().out_state_waiting.get(), 1);

        // Performing housekeeping multiple times should not make a difference.
        assert!(manager
            .perform_housekeeping(&mut rng, clock.now())
            .is_empty());
        assert!(manager
            .perform_housekeeping(&mut rng, clock.now())
            .is_empty());
        assert!(manager
            .perform_housekeeping(&mut rng, clock.now())
            .is_empty());
        assert!(manager
            .perform_housekeeping(&mut rng, clock.now())
            .is_empty());

        // Advancing the clock will trigger a reconnection on the next housekeeping.
        clock.advance_time(2_000);
        assert!(dials(
            addr_a,
            &manager.perform_housekeeping(&mut rng, clock.now())
        ));
        assert_eq!(manager.metrics().out_state_connecting.get(), 1);
        assert_eq!(manager.metrics().out_state_waiting.get(), 0);

        // This time the connection succeeds.
        assert!(manager
            .handle_dial_outcome(DialOutcome::Successful {
                addr: addr_a,
                handle: 99,
                node_id: id_a,
                when: clock.now(),
            },)
            .is_none());
        assert_eq!(manager.metrics().out_state_connecting.get(), 0);
        assert_eq!(manager.metrics().out_state_connected.get(), 1);

        // The routing table should have been updated and should return the handle.
        assert_eq!(manager.get_route(id_a), Some(&99));
        assert_eq!(manager.get_addr(id_a), Some(addr_a));

        // Time passes, and our connection drops. Reconnecting should be immediate.
        assert!(manager
            .perform_housekeeping(&mut rng, clock.now())
            .is_empty());
        clock.advance_time(20_000);
        assert!(dials(
            addr_a,
            &manager.handle_connection_drop(addr_a, clock.now())
        ));
        assert_eq!(manager.metrics().out_state_connecting.get(), 1);
        assert_eq!(manager.metrics().out_state_waiting.get(), 0);

        // The route should have been cleared.
        assert!(manager.get_route(id_a).is_none());
        assert!(manager.get_addr(id_a).is_none());

        // Reconnection is already in progress, so we do not expect another request on housekeeping.
        assert!(manager
            .perform_housekeeping(&mut rng, clock.now())
            .is_empty());
    }

    #[test]
    fn connections_forgotten_after_too_many_tries() {
        init_logging();

        let mut rng = crate::new_rng();
        let mut clock = TestClock::new();

        let addr_a: SocketAddr = "1.2.3.4:1234".parse().unwrap();
        // Address `addr_b` will be a known address.
        let addr_b: SocketAddr = "5.6.7.8:5678".parse().unwrap();

        let mut manager = OutgoingManager::<u32, TestDialerError>::new(test_config());

        // First, attempt to connect. Tests are set to 3 retries after 2, 4 and 8 seconds.
        assert!(dials(
            addr_a,
            &manager.learn_addr(addr_a, false, clock.now())
        ));
        assert!(dials(
            addr_b,
            &manager.learn_addr(addr_b, true, clock.now())
        ));

        // Fail the first connection attempts, not triggering a retry (timeout not reached yet).
        assert!(manager
            .handle_dial_outcome(DialOutcome::Failed {
                addr: addr_a,
                error: TestDialerError { id: 10 },
                when: clock.now(),
            },)
            .is_none());
        assert!(manager
            .handle_dial_outcome(DialOutcome::Failed {
                addr: addr_b,
                error: TestDialerError { id: 11 },
                when: clock.now(),
            },)
            .is_none());

        // Learning the address again should not cause a reconnection.
        assert!(manager.learn_addr(addr_a, false, clock.now()).is_none());
        assert!(manager.learn_addr(addr_b, false, clock.now()).is_none());

        assert!(manager
            .perform_housekeeping(&mut rng, clock.now())
            .is_empty());
        assert!(manager.learn_addr(addr_a, false, clock.now()).is_none());
        assert!(manager.learn_addr(addr_b, false, clock.now()).is_none());

        // After 1.999 seconds, reconnection should still be delayed.
        clock.advance_time(1_999);
        assert!(manager
            .perform_housekeeping(&mut rng, clock.now())
            .is_empty());

        // Adding 0.001 seconds finally is enough to reconnect.
        clock.advance_time(1);
        let requests = manager.perform_housekeeping(&mut rng, clock.now());
        assert!(dials(addr_a, &requests));
        assert!(dials(addr_b, &requests));

        // Waiting for more than the reconnection delay should not be harmful or change
        // anything, as  we are currently connecting.
        clock.advance_time(6_000);

        assert!(manager
            .perform_housekeeping(&mut rng, clock.now())
            .is_empty());

        // Fail the connection again, wait 3.999 seconds, expecting no reconnection.
        assert!(manager
            .handle_dial_outcome(DialOutcome::Failed {
                addr: addr_a,
                error: TestDialerError { id: 40 },
                when: clock.now(),
            },)
            .is_none());
        assert!(manager
            .handle_dial_outcome(DialOutcome::Failed {
                addr: addr_b,
                error: TestDialerError { id: 41 },
                when: clock.now(),
            },)
            .is_none());

        clock.advance_time(3_999);
        assert!(manager
            .perform_housekeeping(&mut rng, clock.now())
            .is_empty());

        // Adding 0.001 seconds finally again pushes us over the threshold.
        clock.advance_time(1);
        let requests = manager.perform_housekeeping(&mut rng, clock.now());
        assert!(dials(addr_a, &requests));
        assert!(dials(addr_b, &requests));

        // Fail the connection quickly.
        clock.advance_time(25);
        assert!(manager
            .handle_dial_outcome(DialOutcome::Failed {
                addr: addr_a,
                error: TestDialerError { id: 10 },
                when: clock.now(),
            },)
            .is_none());
        assert!(manager
            .handle_dial_outcome(DialOutcome::Failed {
                addr: addr_b,
                error: TestDialerError { id: 10 },
                when: clock.now(),
            },)
            .is_none());
        assert!(manager
            .perform_housekeeping(&mut rng, clock.now())
            .is_empty());

        // The last attempt should happen 8 seconds after the error, not the last attempt.
        clock.advance_time(7_999);
        assert!(manager
            .perform_housekeeping(&mut rng, clock.now())
            .is_empty());

        clock.advance_time(1);
        let requests = manager.perform_housekeeping(&mut rng, clock.now());
        assert!(dials(addr_a, &requests));
        assert!(dials(addr_b, &requests));

        // Fail the last attempt. No more reconnections should be happening.
        assert!(manager
            .handle_dial_outcome(DialOutcome::Failed {
                addr: addr_a,
                error: TestDialerError { id: 10 },
                when: clock.now(),
            },)
            .is_none());
        assert!(manager
            .handle_dial_outcome(DialOutcome::Failed {
                addr: addr_b,
                error: TestDialerError { id: 10 },
                when: clock.now(),
            },)
            .is_none());

        // Only the unforgettable address should be reconnecting.
        let requests = manager.perform_housekeeping(&mut rng, clock.now());
        assert!(!dials(addr_a, &requests));
        assert!(dials(addr_b, &requests));

        // But not `addr_a`, even after a long wait.
        clock.advance_time(1_000_000_000);
        assert!(manager
            .perform_housekeeping(&mut rng, clock.now())
            .is_empty());
    }

    #[test]
    fn blocking_works() {
        init_logging();

        let mut rng = crate::new_rng();
        let mut clock = TestClock::new();

        let addr_a: SocketAddr = "1.2.3.4:1234".parse().unwrap();
        // We use `addr_b` as an unforgettable address, which does not mean it cannot be blocked!
        let addr_b: SocketAddr = "5.6.7.8:5678".parse().unwrap();
        let addr_c: SocketAddr = "9.0.1.2:9012".parse().unwrap();
        let id_a = NodeId::random(&mut rng);
        let id_b = NodeId::random(&mut rng);
        let id_c = NodeId::random(&mut rng);

        let mut manager = OutgoingManager::<u32, TestDialerError>::new(test_config());

        // Block `addr_a` from the start.
        assert!(manager
            .block_addr(
                addr_a,
                clock.now(),
                BlocklistJustification::MissingChainspecHash,
                &mut rng,
            )
            .is_none());

        // Learning both `addr_a` and `addr_b` should only trigger a connection to `addr_b` now.
        assert!(manager.learn_addr(addr_a, false, clock.now()).is_none());
        assert!(dials(
            addr_b,
            &manager.learn_addr(addr_b, true, clock.now())
        ));

        assert!(manager
            .perform_housekeeping(&mut rng, clock.now())
            .is_empty());

        // Fifteen seconds later we succeed in connecting to `addr_b`.
        clock.advance_time(15_000);
        assert!(manager
            .handle_dial_outcome(DialOutcome::Successful {
                addr: addr_b,
                handle: 101,
                node_id: id_b,
                when: clock.now(),
            },)
            .is_none());
        assert_eq!(manager.get_route(id_b), Some(&101));

        // Invariant through housekeeping.
        assert!(manager
            .perform_housekeeping(&mut rng, clock.now())
            .is_empty());

        assert_eq!(manager.get_route(id_b), Some(&101));

        // Another fifteen seconds later, we block `addr_b`.
        clock.advance_time(15_000);
        assert!(disconnects(
            101,
            &manager.block_addr(
                addr_b,
                clock.now(),
                BlocklistJustification::MissingChainspecHash,
                &mut rng,
            )
        ));

        // `addr_c` will be blocked during the connection phase.
        assert!(dials(
            addr_c,
            &manager.learn_addr(addr_c, false, clock.now())
        ));
        assert!(manager
            .block_addr(
                addr_c,
                clock.now(),
                BlocklistJustification::MissingChainspecHash,
                &mut rng,
            )
            .is_none());

        // We are still expect to provide a dial outcome, but afterwards, there should be no
        // route to C and an immediate disconnection should be queued.
        assert!(disconnects(
            42,
            &manager.handle_dial_outcome(DialOutcome::Successful {
                addr: addr_c,
                handle: 42,
                node_id: id_c,
                when: clock.now(),
            },)
        ));

        assert!(manager
            .perform_housekeeping(&mut rng, clock.now())
            .is_empty());

        assert!(manager.get_route(id_c).is_none());

        // At this point, we have blocked all three addresses. 30 seconds later, the first one is
        // unblocked due to the block timing out.

        clock.advance_time(30_000);
        assert!(dials(
            addr_a,
            &manager.perform_housekeeping(&mut rng, clock.now())
        ));

        // Fifteen seconds later, B and C are still blocked, but we redeem B early.
        clock.advance_time(15_000);
        assert!(manager
            .perform_housekeeping(&mut rng, clock.now())
            .is_empty());

        assert!(dials(addr_b, &manager.redeem_addr(addr_b, clock.now())));

        // Succeed both connections, and ensure we have routes to both.
        assert!(manager
            .handle_dial_outcome(DialOutcome::Successful {
                addr: addr_b,
                handle: 77,
                node_id: id_b,
                when: clock.now(),
            },)
            .is_none());
        assert!(manager
            .handle_dial_outcome(DialOutcome::Successful {
                addr: addr_a,
                handle: 66,
                node_id: id_a,
                when: clock.now(),
            },)
            .is_none());

        assert_eq!(manager.get_route(id_a), Some(&66));
        assert_eq!(manager.get_route(id_b), Some(&77));
    }

    #[test]
    fn loopback_handled_correctly() {
        init_logging();

        let mut rng = crate::new_rng();
        let mut clock = TestClock::new();

        let loopback_addr: SocketAddr = "1.2.3.4:1234".parse().unwrap();

        let mut manager = OutgoingManager::<u32, TestDialerError>::new(test_config());

        // Loopback addresses are connected to only once, and then marked as loopback forever.
        assert!(dials(
            loopback_addr,
            &manager.learn_addr(loopback_addr, false, clock.now())
        ));

        assert!(manager
            .handle_dial_outcome(DialOutcome::Loopback {
                addr: loopback_addr,
            },)
            .is_none());

        assert!(manager
            .perform_housekeeping(&mut rng, clock.now())
            .is_empty());

        // Learning loopbacks again should not trigger another connection
        assert!(manager
            .learn_addr(loopback_addr, false, clock.now())
            .is_none());

        // Blocking loopbacks does not result in a block, since regular blocks would clear after
        // some time.
        assert!(manager
            .block_addr(
                loopback_addr,
                clock.now(),
                BlocklistJustification::MissingChainspecHash,
                &mut rng,
            )
            .is_none());

        clock.advance_time(1_000_000_000);

        assert!(manager
            .perform_housekeeping(&mut rng, clock.now())
            .is_empty());
    }

    #[test]
    fn connected_peers_works() {
        init_logging();

        let mut rng = crate::new_rng();
        let clock = TestClock::new();

        let addr_a: SocketAddr = "1.2.3.4:1234".parse().unwrap();
        let addr_b: SocketAddr = "5.6.7.8:5678".parse().unwrap();

        let id_a = NodeId::random(&mut rng);
        let id_b = NodeId::random(&mut rng);

        let mut manager = OutgoingManager::<u32, TestDialerError>::new(test_config());

        manager.learn_addr(addr_a, false, clock.now());
        manager.learn_addr(addr_b, true, clock.now());

        manager.handle_dial_outcome(DialOutcome::Successful {
            addr: addr_a,
            handle: 22,
            node_id: id_a,
            when: clock.now(),
        });
        manager.handle_dial_outcome(DialOutcome::Successful {
            addr: addr_b,
            handle: 33,
            node_id: id_b,
            when: clock.now(),
        });

        let mut peer_ids: Vec<_> = manager.connected_peers().collect();
        let mut expected = vec![id_a, id_b];

        peer_ids.sort();
        expected.sort();

        assert_eq!(peer_ids, expected);
    }

    #[test]
    fn sweeping_works() {
        init_logging();

        let mut rng = crate::new_rng();
        let mut clock = TestClock::new();

        let addr_a: SocketAddr = "1.2.3.4:1234".parse().unwrap();

        let id_a = NodeId::random(&mut rng);

        let mut manager = OutgoingManager::<u32, TestDialerError>::new(test_config());

        // Trigger a new connection via learning an address.
        assert!(dials(
            addr_a,
            &manager.learn_addr(addr_a, false, clock.now())
        ));

        // We now let enough time pass to cause the connection to be considered failed aborted.
        // No effects are expected at this point.
        clock.advance_time(50_000);
        assert!(manager
            .perform_housekeeping(&mut rng, clock.now())
            .is_empty());

        // The connection will now experience a regular failure. Since this is the first connection
        // failure, it should reconnect after 2 seconds.
        clock.advance_time(2_000);
        assert!(dials(
            addr_a,
            &manager.perform_housekeeping(&mut rng, clock.now())
        ));

        // We now simulate the second connection (`handle: 2`) succeeding first, after 1 second.
        clock.advance_time(1_000);
        assert!(manager
            .handle_dial_outcome(DialOutcome::Successful {
                addr: addr_a,
                handle: 2,
                node_id: id_a,
                when: clock.now(),
            })
            .is_none());

        // A route should now be established.
        assert_eq!(manager.get_route(id_a), Some(&2));

        // More time passes and the first connection attempt finally finishes.
        clock.advance_time(30_000);
        assert!(manager
            .handle_dial_outcome(DialOutcome::Successful {
                addr: addr_a,
                handle: 1,
                node_id: id_a,
                when: clock.now(),
            })
            .is_none());

        // We now expect to be connected through the first connection (see documentation).
        assert_eq!(manager.get_route(id_a), Some(&1));
    }

    #[test]
    fn blocking_not_overridden_by_racing_failed_connections() {
        init_logging();

        let mut rng = crate::new_rng();
        let mut clock = TestClock::new();

        let addr_a: SocketAddr = "1.2.3.4:1234".parse().unwrap();

        let mut manager = OutgoingManager::<u32, TestDialerError>::new(test_config());

        assert!(!manager.is_blocked(addr_a));

        // Block `addr_a` from the start.
        assert!(manager
            .block_addr(
                addr_a,
                clock.now(),
                BlocklistJustification::MissingChainspecHash,
                &mut rng,
            )
            .is_none());
        assert!(manager.is_blocked(addr_a));

        clock.advance_time(60);

        // Receive an "illegal" dial outcome, even though we did not dial.
        assert!(manager
            .handle_dial_outcome(DialOutcome::Failed {
                addr: addr_a,
                error: TestDialerError { id: 12345 },

                // The moment the connection attempt failed.
                when: clock.now(),
            })
            .is_none());

        // The failed connection should _not_ have reset the block!
        assert!(manager.is_blocked(addr_a));
        clock.advance_time(60);
        assert!(manager.is_blocked(addr_a));

        assert!(manager
            .perform_housekeeping(&mut rng, clock.now())
            .is_empty());
        assert!(manager.is_blocked(addr_a));
    }

    #[test]
    fn emits_and_accepts_pings() {
        init_logging();

        let mut rng = crate::new_rng();
        let mut clock = TestClock::new();

        let addr: SocketAddr = "1.2.3.4:1234".parse().unwrap();
        let id = NodeId::random(&mut rng);

        // Setup a connection and put it into the connected state.
        let mut manager = OutgoingManager::<u32, TestDialerError>::new(test_config());

        // Trigger a new connection via learning an address.
        assert!(dials(addr, &manager.learn_addr(addr, false, clock.now())));

        assert!(manager
            .handle_dial_outcome(DialOutcome::Successful {
                addr,
                handle: 1,
                node_id: id,
                when: clock.now(),
            })
            .is_none());

        // Initial housekeeping should do nothing.
        assert!(manager
            .perform_housekeeping(&mut rng, clock.now())
            .is_empty());

        // Go through 50 pings, which should be happening every 5 seconds.
        for _ in 0..50 {
            clock.advance(Duration::from_secs(3));
            assert!(manager
                .perform_housekeeping(&mut rng, clock.now())
                .is_empty());
            clock.advance(Duration::from_secs(2));

            let (_first_nonce, peer_id) = assert_matches!(
                manager
                    .perform_housekeeping(&mut rng, clock.now())
                    .as_slice(),
                &[DialRequest::SendPing { nonce, peer_id, ..  }] => (nonce, peer_id)
            );
            assert_eq!(peer_id, id);

            // After a second, nothing should have changed.
            assert!(manager
                .perform_housekeeping(&mut rng, clock.now())
                .is_empty());

            clock.advance(Duration::from_secs(1));
            // Waiting another second (two in total) should trigger another ping.
            clock.advance(Duration::from_secs(1));

            let (second_nonce, peer_id) = assert_matches!(
                manager
                    .perform_housekeeping(&mut rng, clock.now())
                    .as_slice(),
                &[DialRequest::SendPing { nonce, peer_id, ..  }] => (nonce, peer_id)
            );

            // Ensure the ID is correct.
            assert_eq!(peer_id, id);

            // Pong arrives 1 second later.
            clock.advance(Duration::from_secs(1));

            // We now feed back the ping with the correct nonce. This should not result in a ban.
            assert!(!manager.record_pong(
                peer_id,
                TaggedTimestamp::from_parts(clock.now(), second_nonce),
            ));

            // This resets the "cycle", the next ping is due in 5 seconds.
        }

        // Now we are going to miss 4 pings in a row and expect a disconnect.
        clock.advance(Duration::from_secs(5));
        assert_matches!(
            manager
                .perform_housekeeping(&mut rng, clock.now())
                .as_slice(),
            &[DialRequest::SendPing { .. }]
        );
        clock.advance(Duration::from_secs(2));
        assert_matches!(
            manager
                .perform_housekeeping(&mut rng, clock.now())
                .as_slice(),
            &[DialRequest::SendPing { .. }]
        );
        clock.advance(Duration::from_secs(2));
        assert_matches!(
            manager
                .perform_housekeeping(&mut rng, clock.now())
                .as_slice(),
            &[DialRequest::SendPing { .. }]
        );
        clock.advance(Duration::from_secs(2));
        assert_matches!(
            manager
                .perform_housekeeping(&mut rng, clock.now())
                .as_slice(),
            &[DialRequest::SendPing { .. }]
        );

        // This results in a disconnect, followed by a reconnect.
        clock.advance(Duration::from_secs(2));
        let dial_addr = assert_matches!(
            manager
                .perform_housekeeping(&mut rng, clock.now())
                .as_slice(),
            &[DialRequest::Disconnect { .. }, DialRequest::Dial { addr, .. }] => addr
        );

        assert_eq!(dial_addr, addr);
    }

    #[test]
    fn indicates_issue_when_excessive_pongs_are_encountered() {
        let mut rng = crate::new_rng();
        let mut clock = TestClock::new();

        let addr: SocketAddr = "1.2.3.4:1234".parse().unwrap();
        let id = NodeId::random(&mut rng);

        // Ensure we have one connected node.
        let mut manager = OutgoingManager::<u32, TestDialerError>::new(test_config());

        assert!(dials(addr, &manager.learn_addr(addr, false, clock.now())));
        assert!(manager
            .handle_dial_outcome(DialOutcome::Successful {
                addr,
                handle: 1,
                node_id: id,
                when: clock.now(),
            })
            .is_none());

        clock.advance(Duration::from_millis(50));

        // We can now receive excessive pongs.
        assert!(!manager.record_pong(id, TaggedTimestamp::from_parts(clock.now(), rng.gen())));
        assert!(!manager.record_pong(id, TaggedTimestamp::from_parts(clock.now(), rng.gen())));
        assert!(!manager.record_pong(id, TaggedTimestamp::from_parts(clock.now(), rng.gen())));
        assert!(!manager.record_pong(id, TaggedTimestamp::from_parts(clock.now(), rng.gen())));
        assert!(!manager.record_pong(id, TaggedTimestamp::from_parts(clock.now(), rng.gen())));
        assert!(!manager.record_pong(id, TaggedTimestamp::from_parts(clock.now(), rng.gen())));
        assert!(manager.record_pong(id, TaggedTimestamp::from_parts(clock.now(), rng.gen())));
    }

    #[test]
    fn unblocking_in_variant_block_time() {
        init_logging();

        let mut rng = crate::new_rng();
        let mut clock = TestClock::new();
        let addr_a: SocketAddr = "1.2.3.4:1234".parse().unwrap();
        let mut manager = OutgoingManager::<u32, TestDialerError>::new(config_variant_unblock());

        assert!(!manager.is_blocked(addr_a));

        // Block `addr_a` from the start.
        assert!(manager
            .block_addr(
                addr_a,
                clock.now(),
                BlocklistJustification::MissingChainspecHash,
                &mut rng,
            )
            .is_none());
        assert!(manager.is_blocked(addr_a));

        clock.advance_time(config_variant_unblock().unblock_after_max.as_millis() as u64 + 1);
        assert!(dials(
            addr_a,
            &manager.perform_housekeeping(&mut rng, clock.now())
        ));
        assert!(!manager.is_blocked(addr_a));
    }
}
