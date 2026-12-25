use anyhow::{Context, Result, ensure};
use reqwest::Client;
use serde::Serialize;
use std::time::{Duration, Instant};

const ENDPOINT: &str = "https://speed.cloudflare.com/__up";
const KIB: usize = 1024;
const MIB: usize = 1024 * KIB;

#[derive(Serialize)]
pub struct Measurement {
    upload_mbps: f64,
    workers: u16,
}

pub async fn measure(proxy: &str) -> Result<Measurement> {
    let client = crate::photos::client(proxy)?;
    let upload_mbps = tokio::time::timeout(Duration::from_secs(25), measure_at(&client, ENDPOINT))
        .await
        .context("Speed test timed out; try again or enter your upload speed manually")??;
    Ok(Measurement {
        upload_mbps,
        workers: crate::config::recommend_threads(upload_mbps)?,
    })
}

async fn measure_at(client: &Client, endpoint: &str) -> Result<f64> {
    // Warm the TLS connection and size the first timed sample for slow uplinks.
    let warmup = post_sample(client, endpoint, 64 * KIB).await?;
    let sample = if warmup > Duration::from_millis(700) {
        256 * KIB
    } else if warmup > Duration::from_millis(350) {
        512 * KIB
    } else {
        MIB
    };
    let elapsed = post_sample(client, endpoint, sample).await?;
    if elapsed >= Duration::from_millis(600) {
        return Ok(mbps(sample, elapsed));
    }
    let larger = ((sample as f64 * 0.8 / elapsed.as_secs_f64()) as usize)
        .clamp(2 * sample, 8 * MIB - 64 * KIB - sample);
    let elapsed = post_sample(client, endpoint, larger).await?;
    Ok(mbps(larger, elapsed))
}

async fn post_sample(client: &Client, endpoint: &str, size: usize) -> Result<Duration> {
    let data = vec![0; size];
    let start = Instant::now();
    let mut response = client
        .post(endpoint)
        .header("content-type", "application/octet-stream")
        .body(data)
        .send()
        .await
        .map_err(reqwest::Error::without_url)
        .context("Could not reach the upload speed test")?;
    ensure!(
        response.status().is_success(),
        "Upload speed test returned HTTP {}",
        response.status()
    );
    let elapsed = start.elapsed();
    // Drain the small acknowledgement to let the next sample reuse the connection.
    let mut received = 0;
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(reqwest::Error::without_url)?
    {
        received += chunk.len();
        ensure!(
            received <= 64 * KIB,
            "Unexpected upload speed test response"
        );
    }
    Ok(elapsed)
}

fn mbps(bytes: usize, elapsed: Duration) -> f64 {
    bytes as f64 * 8.0 / elapsed.as_secs_f64().max(0.001) / 1_000_000.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, body::Bytes, extract::DefaultBodyLimit, routing::post};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    #[tokio::test]
    async fn measures_against_a_local_receiver_within_the_byte_budget() {
        let total = Arc::new(AtomicUsize::new(0));
        let observed = total.clone();
        let app = Router::new()
            .route(
                "/test",
                post(move |body: Bytes| {
                    observed.fetch_add(body.len(), Ordering::Relaxed);
                    async { "ok" }
                }),
            )
            .layer(DefaultBodyLimit::max(8 * MIB));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/test", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = Client::builder().no_proxy().build().unwrap();
        let speed = measure_at(&client, &endpoint).await.unwrap();
        assert!(speed.is_finite() && speed > 0.0);
        assert!((320 * KIB..=8 * MIB).contains(&total.load(Ordering::Relaxed)));
    }
}
