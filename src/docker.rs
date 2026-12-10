mod contract {
    #![allow(non_snake_case)]

    use std::collections::HashMap;
    use serde::Deserialize;

    #[derive(Deserialize)]
    pub struct Container {
        pub Id: String,
        pub Names: Vec<String>
    }

    #[derive(Deserialize)]
    pub struct ContainerState {
        pub Running: bool,
        pub Restarting: bool,
        #[serde(deserialize_with = "deserialize_null_default", default)]
        pub StartedAt: String
    }

    #[derive(Deserialize)]
    pub struct ContainerInspect {
        pub State: ContainerState,
        pub RestartCount: u32
    }

    #[derive(Deserialize)]
    pub struct MemoryStats {
        #[serde(deserialize_with = "deserialize_null_default", default)]
        pub stats: HashMap<String, u64>,
        #[serde(default)]
        pub usage: u64
    }

    #[derive(Default, Deserialize)]
    pub struct CpuUsage {
        pub total_usage: u64
    }

    #[derive(Deserialize)]
    pub struct CpuStats {
        pub cpu_usage: CpuUsage,
        #[serde(default)]
        pub system_cpu_usage: u64
    }

    #[derive(Deserialize)]
    pub struct Network {
        pub rx_bytes: u64,
        pub tx_bytes: u64
    }

    #[derive(Deserialize)]
    pub struct BlkioServiceBytesStat {
        pub op: String,
        pub value: u64
    }

    #[derive(Default, Deserialize)]
    pub struct BlkioStats {
        #[serde(deserialize_with = "deserialize_null_default", default)]
        pub io_service_bytes_recursive: Vec<BlkioServiceBytesStat>
    }

    #[derive(Deserialize)]
    pub struct ContainerStats {
        pub cpu_stats: CpuStats,
        pub memory_stats: MemoryStats,
        #[serde(deserialize_with = "deserialize_null_default", default)]
        pub networks: HashMap<String, Network>,
        #[serde(deserialize_with = "deserialize_null_default", default)]
        pub blkio_stats: BlkioStats
    }

    #[derive(Deserialize)]
    pub struct Image {
        pub Id: String,
        pub Containers: u32,
        #[serde(deserialize_with = "deserialize_null_default", default)]
        pub RepoTags: Vec<String>,
        pub Size: u64
    }

    #[derive(Deserialize)]
    pub struct VolumeUsage {
        pub RefCount: u32,
        pub Size: u64
    }

    #[derive(Deserialize)]
    pub struct Volume {
        pub Name: String,
        pub UsageData: VolumeUsage
    }

    #[derive(Deserialize)]
    pub struct DataUsage {
        pub Images: Vec<Image>,
        pub Containers: Vec<Container>,
        #[serde(deserialize_with = "deserialize_null_default", default)]
        pub Volumes: Vec<Volume>
    }

    fn deserialize_null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
    where
        T: Default + Deserialize<'de>,
        D: serde::Deserializer<'de>,
    {
        let opt = Option::deserialize(deserializer)?;
        Ok(opt.unwrap_or_default())
    }
}

use std::error::Error;
use std::future::Future;
use std::time::Duration;
use http_body_util::{BodyExt, Empty};
use hyper::body::Bytes;
use hyper::client::conn::http1;
use hyper::header::HOST;
use hyper::{Request, StatusCode};
use hyper_util::rt::TokioIo;
use log::error;
use tokio::net::UnixStream;
use tokio::time;

pub use contract::*;

const SOCKET: &str = "/var/run/docker.sock";

// A fresh connection per request: connecting to a local socket is cheap, and with no pool nothing is held between scrapes
async fn fetch(endpoint: &str) -> Result<(StatusCode, Bytes), Box<dyn Error + Send + Sync>> {
    let stream = UnixStream::connect(SOCKET).await?;
    let (mut sender, connection) = http1::handshake(TokioIo::new(stream)).await?;

    // Drives the socket I/O; it ends once the response is read and the sender is dropped
    tokio::spawn(async move {
        connection.await.unwrap_or(());
    });

    // HTTP/1.1 requires a Host header and Docker rejects requests without one; its value is irrelevant over a Unix socket
    let req = Request::get(endpoint).header(HOST, "docker").body(Empty::<Bytes>::new())?;
    let res = sender.send_request(req).await?;
    let status = res.status();
    let body = res.into_body().collect().await?.to_bytes();

    Ok((status, body))
}

// Error bodies are logged lossily, since they need not be UTF-8, and cut short, since a whole /system/df response can be large
fn excerpt(body: &[u8]) -> String {
    const MAX_LEN: usize = 1024;
    let text = String::from_utf8_lossy(&body[..body.len().min(MAX_LEN)]);

    if body.len() > MAX_LEN {
        format!("{text}... ({} bytes in total)", body.len())
    } else {
        text.into_owned()
    }
}

async fn get<T: serde::de::DeserializeOwned>(endpoint: &str) -> Option<T> {
    // The timeout covers reading the body as well, not only the response headers
    match time::timeout(Duration::from_secs(15), fetch(endpoint)).await {
        Err(_) => {
            error!("{} timed out.", endpoint);
            None
        }
        Ok(Err(e)) => {
            error!("{} {}", endpoint, e);
            None
        }
        Ok(Ok((status, body))) if !status.is_success() => {
            error!("{} HTTP {} - {}", endpoint, status, excerpt(&body));
            None
        }
        Ok(Ok((_, body))) => match serde_json::from_slice::<T>(&body) {
            Ok(res) => Some(res),
            Err(e) => {
                error!("{} deserialization error {} - {}", endpoint, e, excerpt(&body));
                None
            }
        }
    }
}

pub fn list_containers() -> impl Future<Output = Option<Vec<Container>>> {
    get("/v1.44/containers/json?all=true")
}

pub async fn inspect_container(id: &str) -> Option<ContainerInspect> {
    get(format!("/v1.44/containers/{id}/json").as_str()).await
}

pub async fn get_container_stats(id: &str) -> Option<ContainerStats> {
    // one-shot skips the extra sampling cycle Docker uses to fill precpu_stats, which is not collected here
    get(format!("/v1.44/containers/{id}/stats?stream=false&one-shot=true").as_str()).await
}

pub fn get_data_usage() -> impl Future<Output = Option<DataUsage>> {
    get("/v1.44/system/df")
}