//! Serving warp filters over HTTP, shared by the REST and event stream servers.

use std::{
    convert::Infallible,
    future::{self, Future},
    io,
    net::SocketAddr,
    pin::pin,
    time::Duration,
};

use hyper::{body::Incoming, service::service_fn, Request};
use hyper_util::{
    rt::{TokioExecutor, TokioIo},
    server::{conn::auto, graceful::GracefulShutdown},
};
use tokio::net::{TcpListener, TcpStream};
use tower::{Service, ServiceBuilder, ServiceExt};
use tracing::{debug, error};
use warp::{filters::BoxedFilter, reply::Response, Filter};

/// The address of the client which sent a request, as a request extension.
#[derive(Clone, Copy, Debug)]
struct RemoteAddress(SocketAddr);

/// Extracts the address of the client which sent the request, if known.
///
/// Use this instead of `warp::addr::remote`, which only works with warp's own server.
pub(crate) fn remote_address(
) -> impl Filter<Extract = (Option<SocketAddr>,), Error = Infallible> + Clone {
    warp::ext::optional::<RemoteAddress>()
        .map(|address: Option<RemoteAddress>| address.map(|RemoteAddress(address)| address))
}

/// Binds a non-blocking TCP listener to `address`.
///
/// Must be called from within a tokio runtime.
pub(crate) fn bind(address: SocketAddr) -> io::Result<TcpListener> {
    let listener = std::net::TcpListener::bind(address)?;
    listener.set_nonblocking(true)?;
    TcpListener::from_std(listener)
}

/// Serves `filter` over HTTP/1 and HTTP/2 on connections accepted by `listener`, until `shutdown`
/// completes.
///
/// If `connections_per_second` is set, accepting new connections is rate limited (not requests:
/// any number of requests can be sent over one connection).
///
/// On shutdown, the listener is closed and open connections are closed gracefully; the returned
/// future completes once they all have.
pub(crate) async fn serve(
    listener: TcpListener,
    filter: BoxedFilter<(Response,)>,
    connections_per_second: Option<u64>,
    shutdown: impl Future<Output = ()>,
) {
    let mut rate_limit = connections_per_second.map(|limit| {
        ServiceBuilder::new()
            .rate_limit(limit, Duration::from_secs(1))
            .service_fn(|()| future::ready(Ok::<_, Infallible>(())))
    });
    let graceful = GracefulShutdown::new();
    let mut shutdown = pin!(shutdown);

    loop {
        let (stream, client_address) = tokio::select! {
            () = &mut shutdown => break,
            accepted = async {
                if let Some(rate_limit) = rate_limit.as_mut() {
                    let Ok(_) = rate_limit.ready().await;
                }
                accept(&listener).await
            } => accepted,
        };
        if let Some(rate_limit) = rate_limit.as_mut() {
            // Uses up one of the connections allowed in the current period.
            let Ok(()) = rate_limit.call(()).await;
        }

        let filtered = warp::service(filter.clone());
        let service = service_fn(move |mut request: Request<Incoming>| {
            request
                .extensions_mut()
                .insert(RemoteAddress(client_address));
            // A warp service is always ready, and cloning it is cheap.
            filtered.clone().call(request)
        });
        let watcher = graceful.watcher();
        tokio::spawn(async move {
            let builder = auto::Builder::new(TokioExecutor::new());
            let connection = builder.serve_connection(TokioIo::new(stream), service);
            if let Err(error) = watcher.watch(connection).await {
                debug!(%error, %client_address, "HTTP connection error");
            }
        });
    }

    drop(listener);
    graceful.shutdown().await;
}

/// Accepts the next connection.
///
/// Errors caused by a single connection are skipped. Any other is logged and followed by a pause,
/// as it is likely to be the process running out of file descriptors.
async fn accept(listener: &TcpListener) -> (TcpStream, SocketAddr) {
    loop {
        match listener.accept().await {
            Ok(accepted) => return accepted,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::ConnectionRefused
                        | io::ErrorKind::ConnectionAborted
                        | io::ErrorKind::ConnectionReset
                ) => {}
            Err(error) => {
                error!(%error, "failed to accept HTTP connection");
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        net::{Ipv4Addr, SocketAddr},
        time::{Duration, Instant},
    };

    use futures::future;
    use tokio::{sync::oneshot, task::JoinHandle};
    use warp::{Filter, Reply};

    use super::{bind, remote_address, serve};

    /// Starts a server whose single route replies with the client's address as seen by the server.
    fn start(
        connections_per_second: Option<u64>,
    ) -> (SocketAddr, oneshot::Sender<()>, JoinHandle<()>) {
        let filter = warp::path("address")
            .and(remote_address())
            .map(|address: Option<SocketAddr>| format!("{:?}", address).into_response())
            .boxed();
        let listener = bind((Ipv4Addr::LOCALHOST, 0).into()).unwrap();
        let address = listener.local_addr().unwrap();
        let (shutdown_sender, shutdown_receiver) = oneshot::channel();
        let server = tokio::spawn(serve(
            listener,
            filter,
            connections_per_second,
            async move {
                shutdown_receiver.await.ok();
            },
        ));
        (address, shutdown_sender, server)
    }

    /// Sends a request over a new connection.
    async fn get(server_address: SocketAddr, path: &str) -> reqwest::Response {
        reqwest::Client::new()
            .get(format!("http://{}/{}", server_address, path))
            .send()
            .await
            .unwrap()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn should_serve_filter_and_provide_client_address() {
        let (address, shutdown_sender, server) = start(None);

        let response = get(address, "address").await;
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let body = response.text().await.unwrap();
        assert!(body.starts_with("Some(127.0.0.1:"), "{}", body);

        let response = get(address, "unknown").await;
        assert_eq!(response.status(), reqwest::StatusCode::NOT_FOUND);

        shutdown_sender.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(10), server)
            .await
            .expect("server should shut down")
            .unwrap();
        assert!(reqwest::get(format!("http://{}/address", address))
            .await
            .is_err());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn should_rate_limit_new_connections() {
        let (address, shutdown_sender, server) = start(Some(2));

        // Only two connections are accepted per second, so the third request has to wait for the
        // next period.
        let start = Instant::now();
        let responses = future::join_all((0..3).map(|_| get(address, "address"))).await;
        let elapsed = start.elapsed();
        assert!(responses
            .iter()
            .all(|response| response.status() == reqwest::StatusCode::OK));
        assert!(elapsed >= Duration::from_millis(900), "{:?}", elapsed);

        shutdown_sender.send(()).unwrap();
        server.await.unwrap();
    }
}
