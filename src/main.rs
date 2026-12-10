use std::convert::Infallible;
use std::net::{SocketAddr, Ipv4Addr};
use std::env::{self, VarError};
use simplelog::{SimpleLogger, Config as LogConfig};
use http_body_util::Full;
use hyper::body::{Bytes, Incoming};
use hyper::header::CONTENT_TYPE;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use prometheus::{TextEncoder, Encoder};
use log::{debug, error, info, LevelFilter};
use tokio::net::TcpListener;
use tokio::select;
use tokio::signal::unix::{signal, Signal, SignalKind};
use tokio::sync::Mutex;

mod docker;
mod collector;

use collector::Collector;

pub struct Config {
    port: u16,
    min_log_level: LevelFilter,
    pub collect_image_metrics: bool,
    pub collect_volume_metrics: bool
}

impl Config {
    fn is_truthy(var: Result<String, VarError>, default: bool) -> bool {
        match var {
            Ok(s) => ["1", "true", "yes", "on"].iter().any(|t| s.trim().eq_ignore_ascii_case(t)),
            _ => default
        }
    }

    fn new() -> Config {
        Config {
            port: 9417,
            min_log_level: if Self::is_truthy(env::var("VERBOSE"), cfg!(debug_assertions)) { LevelFilter::Debug } else { LevelFilter::Info },
            collect_image_metrics: Self::is_truthy(env::var("COLLECT_IMAGE_METRICS"), cfg!(debug_assertions)),
            collect_volume_metrics: Self::is_truthy(env::var("COLLECT_VOLUME_METRICS"), cfg!(debug_assertions))
        }
    }
}

fn status(code: StatusCode) -> Response<Full<Bytes>> {
    let mut res = Response::new(Full::default());
    *res.status_mut() = code;
    res
}

async fn handle(req: Request<Incoming>, config: &'static Config, collector: &'static Mutex<Collector>) -> Result<Response<Full<Bytes>>, Infallible> {
    if req.uri().path() != "/metrics" {
        return Ok(status(StatusCode::NOT_FOUND));
    }

    // Scrapes are serialized: trackers register and unregister metrics in the global registry while updating
    let mut collector = collector.lock().await;

    if !collector.update(config).await {
        return Ok(status(StatusCode::REQUEST_TIMEOUT));
    }

    let mut buffer = Vec::new();
    TextEncoder::new().encode(&prometheus::gather(), &mut buffer).unwrap();

    let mut res = Response::new(Full::new(Bytes::from(buffer)));
    res.headers_mut().insert(CONTENT_TYPE, prometheus::TEXT_FORMAT.parse().unwrap());
    Ok(res)
}

async fn wait_for_shutdown(mut signals: [Signal; 3]) {
    let [interrupt, terminate, hangup] = &mut signals;

    select! {
        _ = interrupt.recv() => (),
        _ = terminate.recv() => (),
        _ = hangup.recv() => ()
    }
}

// The work is waiting on the Docker socket, so a single thread is enough; every extra one costs tens of KB
#[tokio::main(flavor = "current_thread")]
async fn main() {
    // Registered first: as PID 1 in a container, the default disposition would ignore SIGTERM
    let signals = [SignalKind::interrupt(), SignalKind::terminate(), SignalKind::hangup()].map(|kind| signal(kind).unwrap());

    let config: &'static Config = Box::leak(Box::new(Config::new()));
    SimpleLogger::init(config.min_log_level, LogConfig::default()).unwrap();

    select! {
        () = wait_for_shutdown(signals) => info!("Exiting."),
        () = serve(config) => ()
    }
}

async fn serve(config: &'static Config) {
    docker::get_data_usage().await.expect("Test Docker socket query failed.");

    let collector: &'static Mutex<Collector> = Box::leak(Box::new(Mutex::new(Collector::new())));

    let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::UNSPECIFIED, config.port))).await.unwrap();

    loop {
        let stream = match listener.accept().await {
            Ok((stream, _)) => stream,
            Err(e) => {
                // e.g. out of file descriptors; back off instead of spinning, as hyper 0.14's AddrIncoming did
                error!("Accept error: {}", e);
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                continue;
            }
        };

        tokio::spawn(async move {
            let service = service_fn(move |req| handle(req, config, collector));

            if let Err(e) = http1::Builder::new().serve_connection(TokioIo::new(stream), service).await {
                debug!("Connection error: {}", e);
            }
        });
    }
}
