//! Tasks run by the component.

#[cfg(test)]
pub(super) mod mock_peer;

use bincode::Options;
use futures::{
    future::{self, Either},
    stream::{SplitSink, SplitStream},
    Future, SinkExt, StreamExt,
};
use openssl::{
    pkey::{PKey, Private},
    ssl::Ssl,
    x509::X509,
};
use prometheus::IntGauge;
use rand::Rng;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::{
    error::Error as StdError,
    fmt::Display,
    io,
    io::ErrorKind,
    net::SocketAddr,
    pin::Pin,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Weak,
    },
    time::Duration,
};
use std::io::Error;
use tokio::{
    net::TcpStream,
    sync::{mpsc::Receiver, watch, OwnedSemaphorePermit, Semaphore},
    time::Instant,
};
use tokio_openssl::SslStream;
use tokio_serde::{Deserializer, Serializer};
use tracing::{
    debug, error, error_span,
    field::{self, Empty},
    info, trace, warn, Instrument, Span,
};

use casper_types::{ProtocolVersion, PublicKey, TimeDiff};

use super::{
    chain_info::ChainInfo,
    counting_format::{ConnectionId, Role},
    error::{ConnectionError, IoError},
    event::{IncomingConnection, OutgoingConnection},
    full_transport,
    limiter::LimiterHandle,
    message::NodeKeyPair,
    message_pack_format::MessagePackFormat,
    EstimatorWeights, Event, FramedTransport, FullTransport, Identity, Message, Metrics, Payload,
    Transport,
};
use crate::{
    components::network::{
        blocklist::BlocklistJustification, framed_transport, outgoing::OutgoingConfig,
        BincodeFormat, Config, FromIncoming,
    },
    effect::{
        announcements::PeerBehaviorAnnouncement, requests::NetworkRequest, AutoClosingResponder,
        EffectBuilder,
    },
    reactor::{EventQueueHandle, QueueKind},
    tls::{self, TlsCert, ValidationError},
    types::NodeId,
    utils::display_error,
};

/// An item on the internal outgoing message queue.
///
/// Contains a reference counted message and an optional responder to call once the message has been
/// successfully handed over to the kernel for sending.
pub(super) type MessageQueueItem<P> = (Arc<Message<P>>, Option<AutoClosingResponder<()>>);

/// The outcome of the handshake process.
struct HandshakeOutcome {
    /// A framed transport for peer.
    framed_transport: FramedTransport,
    /// Public address advertised by the peer.
    public_addr: SocketAddr,
    /// The public key the peer is validating with, if any.
    peer_consensus_public_key: Option<PublicKey>,
    /// Holds the information whether the remote node is syncing.
    is_peer_syncing: bool,
}

/// Low-level TLS connection function.
///
/// Performs the actual TCP+TLS connection setup.
async fn tls_connect<REv>(
    context: &NetworkContext<REv>,
    peer_addr: SocketAddr,
) -> Result<(NodeId, Transport), ConnectionError>
where
    REv: 'static,
{
    let stream = TcpStream::connect(peer_addr)
        .await
        .map_err(ConnectionError::TcpConnection)?;

    stream
        .set_nodelay(true)
        .map_err(ConnectionError::TcpNoDelay)?;

    let mut transport = tls::create_tls_connector(context.our_cert.as_x509(), &context.secret_key)
        .and_then(|connector| connector.configure())
        .and_then(|mut config| {
            config.set_verify_hostname(false);
            config.into_ssl("this-will-not-be-checked.example.com")
        })
        .and_then(|ssl| SslStream::new(ssl, stream))
        .map_err(ConnectionError::TlsInitialization)?;

    SslStream::connect(Pin::new(&mut transport))
        .await
        .map_err(ConnectionError::TlsHandshake)?;

    let peer_cert = transport
        .ssl()
        .peer_certificate()
        .ok_or(ConnectionError::NoPeerCertificate)?;

    let validated_peer_cert = context
        .validate_peer_cert(peer_cert)
        .map_err(ConnectionError::PeerCertificateInvalid)?;

    let peer_id = NodeId::from(validated_peer_cert.public_key_fingerprint());

    Ok((peer_id, transport))
}

/// Initiates a TLS connection to a remote address.
pub(super) async fn connect_outgoing<P, REv>(
    context: Arc<NetworkContext<REv>>,
    peer_addr: SocketAddr,
) -> OutgoingConnection<P>
where
    REv: 'static,
    P: Payload,
{
    let (peer_id, transport) = match tls_connect(&context, peer_addr).await {
        Ok(value) => value,
        Err(error) => return OutgoingConnection::FailedEarly { peer_addr, error },
    };

    // Register the `peer_id` on the [`Span`].
    Span::current().record("peer_id", field::display(peer_id));

    if peer_id == context.our_id {
        info!("outgoing loopback connection");
        return OutgoingConnection::Loopback { peer_addr };
    }

    debug!("Outgoing TLS connection established");

    // Setup connection id and framed transport.
    let connection_id = ConnectionId::from_connection(transport.ssl(), context.our_id, peer_id);
    let framed_transport = framed_transport(transport, context.chain_info.maximum_net_message_size);

    // Negotiate the handshake, concluding the incoming connection process.
    match negotiate_handshake::<P, _>(&context, framed_transport, connection_id).await {
        Ok(HandshakeOutcome {
            framed_transport,
            public_addr,
            peer_consensus_public_key,
            is_peer_syncing: is_syncing,
        }) => {
            if let Some(ref public_key) = peer_consensus_public_key {
                Span::current().record("consensus_key", field::display(public_key));
            }

            if public_addr != peer_addr {
                // We don't need the `public_addr`, as we already connected, but warn anyway.
                warn!(%public_addr, %peer_addr, "peer advertises a different public address than what we connected to");
            }

            // Setup full framed transport, then close down receiving end of the transport.
            let full_transport = full_transport::<P>(
                context.net_metrics.clone(),
                connection_id,
                framed_transport,
                Role::Dialer,
            );
            let (sink, _stream) = full_transport.split();

            OutgoingConnection::Established {
                peer_addr,
                peer_id,
                peer_consensus_public_key,
                sink,
                is_syncing,
            }
        }
        Err(error) => OutgoingConnection::Failed {
            peer_addr,
            peer_id,
            error,
        },
    }
}

/// A context holding all relevant information for networking communication shared across tasks.
pub(crate) struct NetworkContext<REv>
where
    REv: 'static,
{
    /// The handle to the reactor's event queue, used by incoming message handlers to put events
    /// onto the queue.
    event_queue: Option<EventQueueHandle<REv>>,
    /// Our own [`NodeId`].
    our_id: NodeId,
    /// TLS certificate associated with this node's identity.
    our_cert: Arc<TlsCert>,
    /// TLS certificate authority associated with this node's identity.
    network_ca: Option<Arc<X509>>,
    /// Secret key associated with `our_cert`.
    secret_key: Arc<PKey<Private>>,
    /// Weak reference to the networking metrics shared by all sender/receiver tasks.
    net_metrics: Weak<Metrics>,
    /// Chain info extract from chainspec.
    chain_info: ChainInfo,
    /// Optional set of signing keys, to identify as a node during handshake.
    node_key_pair: Option<NodeKeyPair>,
    /// Our own public listening address.
    public_addr: Option<SocketAddr>,
    /// Timeout for handshake completion.
    handshake_timeout: TimeDiff,
    /// Weights to estimate payloads with.
    payload_weights: EstimatorWeights,
    /// The protocol version at which (or under) tarpitting is enabled.
    tarpit_version_threshold: Option<ProtocolVersion>,
    /// If tarpitting is enabled, duration for which connections should be kept open.
    tarpit_duration: TimeDiff,
    /// The chance, expressed as a number between 0.0 and 1.0, of triggering the tarpit.
    tarpit_chance: f32,
    /// Maximum number of demands allowed to be running at once. If 0, no limit is enforced.
    max_in_flight_demands: usize,
    /// Flag indicating whether this node is syncing.
    is_syncing: AtomicBool,
    /// If false, will not allow handshake.
    allow_handshake: bool,
}

impl<REv> NetworkContext<REv> {
    pub(super) fn new(
        cfg: &Config,
        our_identity: Identity,
        node_key_pair: Option<NodeKeyPair>,
        chain_info: ChainInfo,
        net_metrics: &Arc<Metrics>,
        allow_handshake: bool,
    ) -> Self {
        // Set the demand max from configuration, regarding `0` as "unlimited".
        let max_in_flight_demands = if cfg.max_in_flight_demands == 0 {
            usize::MAX
        } else {
            cfg.max_in_flight_demands as usize
        };

        let Identity {
            secret_key,
            tls_certificate,
            network_ca,
        } = our_identity;
        let our_id = NodeId::from(tls_certificate.public_key_fingerprint());

        NetworkContext {
            our_id,
            public_addr: None,
            event_queue: None,
            our_cert: tls_certificate,
            network_ca,
            secret_key,
            net_metrics: Arc::downgrade(net_metrics),
            chain_info,
            node_key_pair,
            handshake_timeout: cfg.handshake_timeout,
            payload_weights: cfg.estimator_weights.clone(),
            tarpit_version_threshold: cfg.tarpit_version_threshold,
            tarpit_duration: cfg.tarpit_duration,
            tarpit_chance: cfg.tarpit_chance,
            max_in_flight_demands,
            is_syncing: AtomicBool::new(false),
            allow_handshake,
        }
    }

    pub(super) fn initialize(
        &mut self,
        our_public_addr: SocketAddr,
        event_queue: EventQueueHandle<REv>,
    ) {
        self.public_addr = Some(our_public_addr);
        self.event_queue = Some(event_queue);
    }

    /// Our own [`NodeId`].
    pub(super) fn our_id(&self) -> NodeId {
        self.our_id
    }

    /// Our own public listening address.
    pub(super) fn public_addr(&self) -> Option<SocketAddr> {
        self.public_addr
    }

    /// Chain info extract from chainspec.
    pub(super) fn chain_info(&self) -> &ChainInfo {
        &self.chain_info
    }

    pub(crate) fn validate_peer_cert(&self, peer_cert: X509) -> Result<TlsCert, ValidationError> {
        match &self.network_ca {
            Some(ca_cert) => tls::validate_cert_with_authority(peer_cert, ca_cert),
            None => tls::validate_self_signed_cert(peer_cert),
        }
    }

    pub(crate) fn network_ca(&self) -> Option<&Arc<X509>> {
        self.network_ca.as_ref()
    }

    pub(crate) fn is_syncing(&self) -> &AtomicBool {
        &self.is_syncing
    }
}

/// Handles an incoming connection.
///
/// Sets up a TLS stream and performs the protocol handshake.
async fn handle_incoming<P, REv>(
    context: Arc<NetworkContext<REv>>,
    stream: TcpStream,
    peer_addr: SocketAddr,
) -> IncomingConnection<P>
where
    REv: From<Event<P>> + 'static,
    P: Payload,
    for<'de> P: Serialize + Deserialize<'de>,
    for<'de> Message<P>: Serialize + Deserialize<'de>,
{
    let (peer_id, transport) = match tokio::time::timeout(
        Duration::from_millis(context.handshake_timeout.millis()),
        server_setup_tls(&context, stream),
    )
    .await
    {
        Ok(Ok(value)) => value,
        Ok(Err(error)) => {
            return IncomingConnection::FailedEarly { peer_addr, error };
        }
        Err(_elapsed) => {
            warn!("server setup timed out");
            return IncomingConnection::FailedEarly {
                peer_addr,
                error: ConnectionError::DidNotSendHandshake,
            };
        }
    };

    // Register the `peer_id` on the [`Span`] for logging the ID from here on out.
    Span::current().record("peer_id", field::display(peer_id));

    if peer_id == context.our_id {
        info!("incoming loopback connection");
        return IncomingConnection::Loopback;
    }

    debug!("Incoming TLS connection established");

    // Setup connection id and framed transport.
    let connection_id = ConnectionId::from_connection(transport.ssl(), context.our_id, peer_id);
    let framed_transport = framed_transport(transport, context.chain_info.maximum_net_message_size);

    // Negotiate the handshake, concluding the incoming connection process.
    match negotiate_handshake::<P, _>(&context, framed_transport, connection_id).await {
        Ok(HandshakeOutcome {
            framed_transport,
            public_addr,
            peer_consensus_public_key,
            is_peer_syncing: _,
        }) => {
            if !context.allow_handshake {
                return IncomingConnection::Failed {
                    peer_addr,
                    peer_id,
                    error: ConnectionError::HandshakeNotAllowed,
                };
            }

            if let Some(ref public_key) = peer_consensus_public_key {
                Span::current().record("consensus_key", field::display(public_key));
            }

            // Establish full transport and close the receiving end.
            let full_transport = full_transport::<P>(
                context.net_metrics.clone(),
                connection_id,
                framed_transport,
                Role::Listener,
            );

            let (_sink, stream) = full_transport.split();

            IncomingConnection::Established {
                peer_addr,
                public_addr,
                peer_id,
                peer_consensus_public_key,
                stream,
            }
        }
        Err(error) => IncomingConnection::Failed {
            peer_addr,
            peer_id,
            error,
        },
    }
}

/// Server-side TLS setup.
///
/// This function groups the TLS setup into a convenient function, enabling the `?` operator.
pub(super) async fn server_setup_tls<REv>(
    context: &NetworkContext<REv>,
    stream: TcpStream,
) -> Result<(NodeId, Transport), ConnectionError> {
    let mut tls_stream = tls::create_tls_acceptor(
        context.our_cert.as_x509().as_ref(),
        context.secret_key.as_ref(),
    )
    .and_then(|ssl_acceptor| Ssl::new(ssl_acceptor.context()))
    .and_then(|ssl| SslStream::new(ssl, stream))
    .map_err(ConnectionError::TlsInitialization)?;

    SslStream::accept(Pin::new(&mut tls_stream))
        .await
        .map_err(ConnectionError::TlsHandshake)?;

    // We can now verify the certificate.
    let peer_cert = tls_stream
        .ssl()
        .peer_certificate()
        .ok_or(ConnectionError::NoPeerCertificate)?;

    let validated_peer_cert = context
        .validate_peer_cert(peer_cert)
        .map_err(ConnectionError::PeerCertificateInvalid)?;

    Ok((
        NodeId::from(validated_peer_cert.public_key_fingerprint()),
        tls_stream,
    ))
}

/// Performs an IO-operation that can time out.
async fn io_timeout<F, T, E>(duration: Duration, future: F) -> Result<T, IoError<E>>
where
    F: Future<Output = Result<T, E>>,
    E: StdError + 'static,
{
    tokio::time::timeout(duration, future)
        .await
        .map_err(|_elapsed| IoError::Timeout)?
        .map_err(IoError::Error)
}

/// Performs an IO-operation that can time out or result in a closed connection.
async fn io_opt_timeout<F, T, E>(duration: Duration, future: F) -> Result<T, IoError<E>>
where
    F: Future<Output = Option<Result<T, E>>>,
    E: StdError + 'static,
{
    let item = tokio::time::timeout(duration, future)
        .await
        .map_err(|_elapsed| IoError::Timeout)?;

    match item {
        Some(Ok(value)) => Ok(value),
        Some(Err(err)) => Err(IoError::Error(err)),
        None => Err(IoError::UnexpectedEof),
    }
}

/// Negotiates a handshake between two peers.
async fn negotiate_handshake<P, REv>(
    context: &NetworkContext<REv>,
    framed: FramedTransport,
    connection_id: ConnectionId,
) -> Result<HandshakeOutcome, ConnectionError>
where
    P: Payload,
{
    let mut encoder = MessagePackFormat;

    // Manually encode a handshake.
    let handshake_message = context.chain_info.create_handshake::<P>(
        context.public_addr.expect("component not initialized"),
        context.node_key_pair.as_ref(),
        connection_id,
        context.is_syncing.load(Ordering::SeqCst),
    );

    let serialized_handshake_message = Pin::new(&mut encoder)
        .serialize(&Arc::new(handshake_message))
        .map_err(ConnectionError::CouldNotEncodeOurHandshake)?;

    // To ensure we are not dead-locking, we split the framed transport here and send the handshake
    // in a background task before awaiting one ourselves. This ensures we can make progress
    // regardless of the size of the outgoing handshake.
    let (mut sink, mut stream) = framed.split();

    let handshake_send = tokio::spawn(io_timeout(context.handshake_timeout.into(), async move {
        sink.send(serialized_handshake_message).await?;
        Ok(sink)
    }));

    // The remote's message should be a handshake, but can technically be any message. We receive,
    // deserialize and check it.
    let remote_message_raw = io_opt_timeout(context.handshake_timeout.into(), stream.next())
        .await
        .map_err(ConnectionError::HandshakeRecv)?;

    // Ensure the handshake was sent correctly.
    let sink = handshake_send
        .await
        .map_err(ConnectionError::HandshakeSenderCrashed)?
        .map_err(ConnectionError::HandshakeSend)?;

    let remote_message: Message<P> = Pin::new(&mut encoder)
        .deserialize(&remote_message_raw)
        .map_err(ConnectionError::InvalidRemoteHandshakeMessage)?;

    if let Message::Handshake {
        network_name,
        public_addr,
        protocol_version,
        consensus_certificate,
        is_syncing,
        chainspec_hash,
    } = remote_message
    {
        debug!(%protocol_version, "handshake received");

        // The handshake was valid, we can check the network name.
        if network_name != context.chain_info.network_name {
            return Err(ConnectionError::WrongNetwork(network_name));
        }

        // If there is a version mismatch, we treat it as a connection error. We do not ban peers
        // for this error, but instead rely on exponential backoff, as bans would result in issues
        // during upgrades where nodes may have a legitimate reason for differing versions.
        //
        // Since we are not using SemVer for versioning, we cannot make any assumptions about
        // compatibility, so we allow only exact version matches.
        if protocol_version != context.chain_info.protocol_version {
            if let Some(threshold) = context.tarpit_version_threshold {
                if protocol_version <= threshold {
                    let mut rng = crate::new_rng();

                    if rng.gen_bool(context.tarpit_chance as f64) {
                        // If tarpitting is enabled, we hold open the connection for a specific
                        // amount of time, to reduce load on other nodes and keep them from
                        // reconnecting.
                        info!(duration=?context.tarpit_duration, "randomly tarpitting node");
                        tokio::time::sleep(Duration::from(context.tarpit_duration)).await;
                    } else {
                        debug!(p = context.tarpit_chance, "randomly not tarpitting node");
                    }
                }
            }
            return Err(ConnectionError::IncompatibleVersion(protocol_version));
        }

        // We check the chainspec hash to ensure peer is using the same chainspec as us.
        // The remote message should always have a chainspec hash at this point since
        // we checked the protocol version previously.
        let peer_chainspec_hash = chainspec_hash.ok_or(ConnectionError::MissingChainspecHash)?;
        if peer_chainspec_hash != context.chain_info.chainspec_hash {
            return Err(ConnectionError::WrongChainspecHash(peer_chainspec_hash));
        }

        let peer_consensus_public_key = consensus_certificate
            .map(|cert| {
                cert.validate(connection_id)
                    .map_err(ConnectionError::InvalidConsensusCertificate)
            })
            .transpose()?;

        let framed_transport = sink
            .reunite(stream)
            .map_err(|_| ConnectionError::FailedToReuniteHandshakeSinkAndStream)?;

        Ok(HandshakeOutcome {
            framed_transport,
            public_addr,
            peer_consensus_public_key,
            is_peer_syncing: is_syncing,
        })
    } else {
        // Received a non-handshake, this is an error.
        Err(ConnectionError::DidNotSendHandshake)
    }
}

/// Runs the server core acceptor loop.
pub(super) async fn server<P, REv>(
    context: Arc<NetworkContext<REv>>,
    listener: tokio::net::TcpListener,
    in_flight: Arc<Semaphore>,
    mut shutdown_receiver: watch::Receiver<()>,
) where
    REv: From<Event<P>> + Send,
    P: Payload,
{
    // The server task is a bit tricky, since it has to wait on incoming connections while at the
    // same time shut down if the networking component is dropped, otherwise the TCP socket will
    // stay open, preventing reuse.

    // We first create a future that never terminates, handling incoming connections:
    let accept_connections = async {
        let event_queue = context.event_queue.expect("component not initialized");
        loop {
            // We handle accept errors here, since they can be caused by a temporary resource
            // shortage or the remote side closing the connection while it is waiting in
            // the queue.
            match listener.accept().await {
                Ok((stream, peer_addr)) => {
                    // The span is lexically scoped to the stream.
                    let span =
                        error_span!("incoming", %peer_addr, peer_id=Empty, consensus_key=Empty);
                    let context = context.clone();
                    let handler_span = span.clone();
                    match in_flight.clone().try_acquire_owned() {
                        Ok(permit) => {
                            tokio::spawn(
                                async move {
                                    let incoming =
                                        handle_incoming(context.clone(), stream, peer_addr).await;
                                    event_queue
                                        .schedule(
                                            Event::IncomingConnection {
                                                incoming: Box::new(incoming),
                                                span,
                                                permit: Box::new(permit),
                                            },
                                            QueueKind::NetworkIncoming,
                                        )
                                        .await;
                                }
                                .instrument(handler_span),
                            );
                        }
                        Err(ref err) => {
                            warn!(%context.our_id, err=display_error(err), "dropping incoming connection during accept due to acqusition error");
                            drop(stream);
                        }
                    };
                }

                // TODO: Handle resource errors gracefully.
                //       In general, two kinds of errors occur here: Local resource exhaustion,
                //       which should be handled by waiting a few milliseconds, or remote connection
                //       errors, which can be dropped immediately.
                //
                //       The code in its current state will consume 100% CPU if local resource
                //       exhaustion happens, as no distinction is made and no delay introduced.
                Err(ref err) => {
                    warn!(%context.our_id, err=display_error(err), "dropping incoming connection during accept");
                    let kind = err.kind();
                    match kind {
                        ErrorKind::ConnectionRefused
                        | ErrorKind::ConnectionReset
                        | ErrorKind::HostUnreachable
                        | ErrorKind::NetworkUnreachable
                        | ErrorKind::ConnectionAborted
                        | ErrorKind::NotConnected => {
                            info!("remote connection error dropping stream");
                        }
                        _ => {}
                    }
                }
            }
        }
    };

    let shutdown_messages = async move { while shutdown_receiver.changed().await.is_ok() {} };

    // Now we can wait for either the `shutdown` channel's remote end to do be dropped or the
    // infinite loop to terminate, which never happens.
    match future::select(Box::pin(shutdown_messages), Box::pin(accept_connections)).await {
        Either::Left(_) => info!(
            %context.our_id,
            "shutting down socket, no longer accepting incoming connections"
        ),
        Either::Right(_) => unreachable!(),
    }
}

/// Network message reader.
///
/// Schedules all received messages until the stream is closed or an error occurs.
#[allow(clippy::too_many_arguments)]
pub(super) async fn message_reader<REv, P>(
    context: Arc<NetworkContext<REv>>,
    mut stream: SplitStream<FullTransport<P>>,
    limiter: LimiterHandle,
    mut close_incoming_receiver: watch::Receiver<()>,
    mut specific_close_incoming_receiver: watch::Receiver<()>,
    peer_id: NodeId,
    span: Span,
    config: OutgoingConfig,
    incoming_connection_permit: Box<OwnedSemaphorePermit>,
) -> io::Result<()>
where
    P: DeserializeOwned + Send + Display + Payload,
    REv: From<Event<P>>
        + FromIncoming<P>
        + From<NetworkRequest<P>>
        + From<PeerBehaviorAnnouncement>
        + Send,
{
    debug!("Spawning reader for {}", peer_id);
    let demands_in_flight = Arc::new(Semaphore::new(context.max_in_flight_demands));
    let event_queue = context.event_queue.expect("component not initialized");

    let read_messages = async move {
        let mut last_received_timestamp = Instant::now();
        let mut invalid_message_count = 0;
        let mut last_received_invalid_ping: Option<Instant> = None;
        while let Some(msg_result) = stream.next().await {
            match msg_result {
                Ok(msg) => {
                    let effect_builder = EffectBuilder::new(event_queue);
                    match msg {
                        Message::Handshake { .. } | Message::Pong { .. } | Message::Payload(_) => {}
                        Message::Ping { .. } => {
                            if last_received_timestamp.elapsed() < config.health.ping_interval {
                                invalid_message_count += 1;
                                if let Some(last_received_invalid_ping) = last_received_invalid_ping
                                {
                                    if last_received_invalid_ping.elapsed()
                                        >= config.health.ping_reset_duration
                                    {
                                        invalid_message_count = 0;
                                    }
                                }
                                last_received_invalid_ping = Some(Instant::now())
                            }

                            if invalid_message_count >= config.health.pong_limit {
                                info!("ping limit tripped");
                                effect_builder
                                    .announce_block_peer_with_justification(
                                        peer_id,
                                        BlocklistJustification::DishonestPeer,
                                    )
                                    .await;
                                return Ok(());
                            }
                            last_received_timestamp = Instant::now();
                        }
                    }
                    trace!(%msg, "message received");

                    //Ensure we have the proper amount
                    // of resources, then push it to the reactor.
                    limiter
                        .request_allowance(
                            msg.payload_incoming_resource_estimate(&context.payload_weights),
                        )
                        .await;

                    match msg.try_into_demand(effect_builder, peer_id) {
                        Ok((event, wait_for_response)) => {
                            // Acquire a permit. If we are handling too many demands at this
                            // time, this will block, halting the processing of new message,
                            // thus letting the peer they have reached their maximum allowance.
                            let in_flight = demands_in_flight
                                .clone()
                                .acquire_owned()
                                .await
                                // Note: Since the semaphore is reference counted, it must
                                //       explicitly be closed for acquisition to fail, which we
                                //       never do. If this happens, there is a bug in the code;
                                //       we exit with an error and close the connection.
                                .map_err(|_| {
                                    io::Error::other("demand limiter semaphore closed unexpectedly")
                                })?;

                            Metrics::record_trie_request_start(&context.net_metrics);

                            let net_metrics = context.net_metrics.clone();
                            // Spawn a future that will eventually send the returned message. It
                            // will essentially buffer the response.
                            tokio::spawn(async move {
                                if let Some(payload) = wait_for_response.await {
                                    // Send message and await its return. `send_message` should
                                    // only return when the message has been buffered, if the
                                    // peer is not accepting data, we will block here until the
                                    // send buffer has sufficient room.
                                    effect_builder.send_message(peer_id, payload).await;

                                    // Note: We could short-circuit the event queue here and
                                    //       directly insert into the outgoing message queue,
                                    //       which may be potential performance improvement.
                                }

                                // Missing else: The handler of the demand did not deem it
                                // worthy a response. Just drop it.

                                // After we have either successfully buffered the message for
                                // sending, failed to do so or did not have a message to send
                                // out, we consider the request handled and free up the permit.
                                Metrics::record_trie_request_end(&net_metrics);
                                drop(in_flight);
                            });

                            // Schedule the created event.
                            event_queue
                                .schedule::<REv>(event, QueueKind::NetworkDemand)
                                .await;
                        }
                        Err(msg) => {
                            // We've received a non-demand message.
                            let queue_kind = if msg.is_low_priority() {
                                QueueKind::NetworkLowPriority
                            } else {
                                QueueKind::NetworkIncoming
                            };

                            event_queue
                                .schedule(
                                    Event::IncomingMessage {
                                        peer_id: Box::new(peer_id),
                                        msg,
                                        span: span.clone(),
                                    },
                                    queue_kind,
                                )
                                .await;
                        }
                    }
                }
                Err(err) => {
                    warn!(
                        err = display_error(&err),
                        "receiving message failed, closing connection"
                    );
                    return Err(err);
                }
            }
        }
        Ok(())
    };

    let shutdown_messages = async move {
        while specific_close_incoming_receiver.changed().await.is_ok() {
            if close_incoming_receiver.changed().await.is_err() {
                info!(
                    "{}",
                    specific_close_incoming_receiver.changed().await.is_ok()
                );
                break;
            }
        }
        info!("shutdown message received");
    };

    // Now we can wait for either the `shutdown` channel's remote end to do be dropped or the
    // while loop to terminate.
    match future::select(Box::pin(shutdown_messages), Box::pin(read_messages)).await {
        Either::Left(_) => info!("shutting down incoming connection message reader"),
        Either::Right(_) => (),
    }
    info!("dropping permit in incoming message reader");
    drop(incoming_connection_permit);
    Ok(())
}

/// Network message sender.
///
/// Reads from a channel and sends all messages, until the stream is closed or an error occurs.
pub(super) async fn message_sender<P>(
    mut queue: Receiver<MessageQueueItem<P>>,
    mut sink: SplitSink<FullTransport<P>, Arc<Message<P>>>,
    limiter: LimiterHandle,
    counter: IntGauge,
) where
    P: Payload,
{
    while let Some((message, opt_responder)) = queue.recv().await {
        counter.dec();

        let estimated_wire_size = match BincodeFormat::default().0.serialized_size(&*message) {
            Ok(size) => size as u32,
            Err(error) => {
                error!(
                    error = display_error(&error),
                    "failed to get serialized size of outgoing message, closing outgoing connection"
                );
                break;
            }
        };
        limiter.request_allowance(estimated_wire_size).await;

        let mut disconnect: Option<String> = None;
        match tokio::time::timeout(Duration::from_secs(1), sink.send(message)).await {
            Ok(Ok(())) => {},
            Ok(Err(err)) => {
                disconnect = Some(
                    format!("FOO {:?}", err)
                );
                // To ensure, metrics are up to date, we close the queue and drain it.
                queue.close();
                info!("FOO Draining");
                while queue.recv().await.is_some() {
                    counter.dec();
                }
            }
            Err(elapsed) => {
                disconnect = Some(
                    format!("FOO {:?}", elapsed)
                );
                // To ensure, metrics are up to date, we close the queue and drain it.
                queue.close();
                while queue.recv().await.is_some() {
                    info!("FOO Draining");
                    counter.dec();
                }
            }
        }
        if let Some(auto_closing_responder) = opt_responder {
            // Since someone is interested in the message, flush the socket to ensure it was sent.
            match tokio::time::timeout(Duration::from_secs(1), sink.flush()).await {
                Ok(Ok(_)) => {
                    auto_closing_responder.respond(()).await;
                }
                Ok(Err(flush_err)) => {
                    disconnect = Some(format!("FOO {:?}", flush_err))
                }
                Err(elapsed) => {
                    disconnect = Some(format!("FOO {:?}", elapsed))
                }
            }

        }
        // We simply error-out if the sink fails, it means that our connection broke.
        if let Some(err_msg) = disconnect {
            info!(
                err = err_msg,
                "message send failed, closing outgoing connection"
            );
            // To ensure, metrics are up to date, we close the queue and drain it.
            queue.close();
            while queue.recv().await.is_some() {
                counter.dec();
            }

            break;
        };
    }
}
