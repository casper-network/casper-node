use std::{net::SocketAddr, sync::Arc};

use once_cell::sync::OnceCell;
use tokio::{net::TcpListener, sync::oneshot};
use tracing::{info, warn};
use warp::{filters::BoxedFilter, reply::Response, Filter, Reply};

use casper_types::ProtocolVersion;

use super::{filters, ReactorEventT};
use crate::{effect::EffectBuilder, utils::http_server};

/// Run the REST HTTP server.
///
/// A message received on `shutdown_receiver` will cause the server to exit cleanly.
pub(super) async fn run<REv: ReactorEventT>(
    listener: TcpListener,
    effect_builder: EffectBuilder<REv>,
    api_version: ProtocolVersion,
    shutdown_receiver: oneshot::Receiver<()>,
    qps_limit: u64,
    local_addr: Arc<OnceCell<SocketAddr>>,
) {
    let filter = rest_filter(effect_builder, api_version);
    serve(listener, filter, shutdown_receiver, qps_limit, local_addr).await
}

/// Run the REST HTTP server with CORS enabled.
///
/// A message received on `shutdown_receiver` will cause the server to exit cleanly.
pub(super) async fn run_with_cors<REv: ReactorEventT>(
    listener: TcpListener,
    effect_builder: EffectBuilder<REv>,
    api_version: ProtocolVersion,
    shutdown_receiver: oneshot::Receiver<()>,
    qps_limit: u64,
    local_addr: Arc<OnceCell<SocketAddr>>,
    cors_origin: String,
) {
    let filter = rest_filter(effect_builder, api_version)
        .with(match cors_origin.as_str() {
            "*" => warp::cors().allow_any_origin(),
            origin => warp::cors().allow_origin(origin),
        })
        .map(Reply::into_response)
        .boxed();
    serve(listener, filter, shutdown_receiver, qps_limit, local_addr).await
}

/// Combines the REST filters.
fn rest_filter<REv: ReactorEventT>(
    effect_builder: EffectBuilder<REv>,
    api_version: ProtocolVersion,
) -> BoxedFilter<(Response,)> {
    let rest_status = filters::create_status_filter(effect_builder, api_version);
    let rest_metrics = filters::create_metrics_filter(effect_builder);
    let rest_validator_changes =
        filters::create_validator_changes_filter(effect_builder, api_version);
    let rest_chainspec_filter = filters::create_chainspec_filter(effect_builder, api_version);

    rest_status
        .or(rest_metrics)
        .unify()
        .or(rest_validator_changes)
        .unify()
        .or(rest_chainspec_filter)
        .unify()
        .boxed()
}

/// Serves `filter` until a message is received on `shutdown_receiver`, then shuts down gracefully.
async fn serve(
    listener: TcpListener,
    filter: BoxedFilter<(Response,)>,
    shutdown_receiver: oneshot::Receiver<()>,
    qps_limit: u64,
    local_addr: Arc<OnceCell<SocketAddr>>,
) {
    match listener.local_addr() {
        Ok(address) => {
            if let Err(err) = local_addr.set(address) {
                warn!(%err, "failed to set local addr for reflection");
            }
            info!(%address, "started REST server");
        }
        Err(error) => warn!(%error, "failed to get local addr of REST server"),
    }

    http_server::serve(listener, filter, Some(qps_limit), async move {
        shutdown_receiver.await.ok();
    })
    .await;
}
