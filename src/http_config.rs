//! HTTP client optimization for low-latency trading
//!
//! This module provides optimized HTTP client configurations specifically
//! designed for high-frequency trading environments where every millisecond counts.

use reqwest::{Client, ClientBuilder};
use std::time::Duration;

/// Connection pre-warming helper
pub async fn prewarm_connections(client: &Client, base_url: &str) -> Result<(), reqwest::Error> {
    // GET request to establish TCP/TLS connection
    let _ = client
        .get(format!("{}/time", base_url))
        .timeout(Duration::from_millis(1000))
        .send()
        .await;

    Ok(())
}

/// Warm the POST /order path by making a request that fails fast
/// This ensures subsequent order submissions get ~330ms latency instead of ~900ms
pub async fn prewarm_order_endpoint(client: &Client, base_url: &str) -> Result<(), reqwest::Error> {
    // First warm TCP/TLS with GET
    let _ = client
        .get(format!("{}/time", base_url))
        .timeout(Duration::from_millis(1000))
        .send()
        .await;

    // Then warm POST path - this will fail auth but warms the route
    let _ = client
        .post(format!("{}/order", base_url))
        .header("Content-Type", "application/json")
        .body("{}")
        .timeout(Duration::from_millis(2000))
        .send()
        .await;

    Ok(())
}

/// Bound signed requests through body completion and never replay them automatically.
pub(crate) fn signed_client_builder() -> ClientBuilder {
    ClientBuilder::new()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(30))
}

/// Return a low-latency trading client that exposes redirects to the caller
/// instead of forwarding signed requests and credentials to another URL.
///
/// # Errors
///
/// Returns a reqwest error if the HTTP client cannot be initialized.
pub fn create_optimized_client() -> Result<Client, reqwest::Error> {
    signed_client_builder()
        // Connection pooling optimizations - aggressive reuse
        .pool_max_idle_per_host(10) // Keep connections alive
        .pool_idle_timeout(Duration::from_secs(90)) // Longer reuse window
        // TCP optimizations
        .tcp_nodelay(true) // Disable Nagle's algorithm for lower latency
        // HTTP/2 optimizations - empirically tuned
        .http2_adaptive_window(true) // Dynamically adjust flow control
        .http2_initial_stream_window_size(512 * 1024) // 512KB - benchmarked optimal
        // HTTP/2 keep-alive to maintain warm connections indefinitely
        .http2_keep_alive_interval(Duration::from_secs(10))
        .http2_keep_alive_timeout(Duration::from_secs(5))
        .http2_keep_alive_while_idle(true)
        // Compression - all algorithms enabled by default in reqwest
        .gzip(true) // Ensure gzip is enabled
        // User agent for identification
        .user_agent("polyfill-rs/0.1.1 (high-frequency-trading)")
        .build()
}

/// Return a co-located trading client that exposes redirects instead of following them.
///
/// # Errors
///
/// Returns a reqwest error if the HTTP client cannot be initialized.
pub fn create_colocated_client() -> Result<Client, reqwest::Error> {
    signed_client_builder()
        // More aggressive connection pooling
        .pool_max_idle_per_host(20) // More connections
        .pool_idle_timeout(Duration::from_secs(60)) // Longer reuse
        // Tighter timeouts for co-located environments
        .connect_timeout(Duration::from_millis(1000)) // 1s connection
        .timeout(Duration::from_millis(10000)) // 10s total
        // TCP optimizations
        .tcp_nodelay(true)
        .tcp_keepalive(Duration::from_secs(30))
        // HTTP/2 with more aggressive keep-alive
        .http2_adaptive_window(true)
        .http2_keep_alive_interval(Duration::from_secs(10))
        .http2_keep_alive_timeout(Duration::from_secs(5))
        .http2_keep_alive_while_idle(true)
        // Disable compression in co-located environments (CPU vs network tradeoff)
        .gzip(false)
        .no_brotli() // Disable brotli compression
        .user_agent("polyfill-rs/0.1.1 (colocated-hft)")
        .build()
}

/// Return a high-latency internet client that exposes redirects instead of following them.
///
/// # Errors
///
/// Returns a reqwest error if the HTTP client cannot be initialized.
pub fn create_internet_client() -> Result<Client, reqwest::Error> {
    signed_client_builder()
        // Conservative connection pooling
        .pool_max_idle_per_host(5)
        .pool_idle_timeout(Duration::from_secs(90))
        // Longer total timeout for internet connections
        .timeout(Duration::from_secs(60))
        // TCP optimizations
        .tcp_nodelay(true)
        .tcp_keepalive(Duration::from_secs(120))
        // HTTP/1.1 might be more reliable over internet
        .http1_title_case_headers()
        // Enable compression (gzip and brotli are enabled by default)
        .gzip(true)
        .user_agent("polyfill-rs/0.1.1 (internet-trading)")
        .build()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn trading_clients_do_not_replay_orders_across_authorities() -> anyhow::Result<()> {
        let mut origin = mockito::Server::new_async().await;
        let mut destination = mockito::Server::new_async().await;
        let redirected = destination
            .mock("POST", "/order")
            .expect(0)
            .create_async()
            .await;
        let location = format!("{}/order", destination.url());
        let redirect = origin
            .mock("POST", "/order")
            .with_status(307)
            .with_header("location", location.as_str())
            .expect(3)
            .create_async()
            .await;

        let order_url = format!("{}/order", origin.url());
        for build in [
            create_optimized_client,
            create_colocated_client,
            create_internet_client,
        ] {
            let response = build()?.post(&order_url).body("{}").send().await?;
            assert_eq!(response.status(), reqwest::StatusCode::TEMPORARY_REDIRECT);
        }

        redirect.assert_async().await;
        redirected.assert_async().await;
        Ok(())
    }

    #[tokio::test]
    async fn optimized_client_bounds_stalled_order_bodies() -> anyhow::Result<()> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;
        use tokio::time::{advance, pause, timeout};

        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let request = create_optimized_client()?
            .post(format!("http://{}/order", listener.local_addr()?))
            .body("{}");
        let (response, _socket) = tokio::try_join!(
            async { Ok::<_, anyhow::Error>(request.send().await?) },
            async {
                let (mut socket, _) = listener.accept().await?;
                socket.read_exact(&mut [0; 1]).await?;
                socket
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{")
                    .await?;
                Ok(socket)
            }
        )?;

        pause();
        advance(Duration::from_secs(31)).await;
        let error = timeout(Duration::from_secs(1), response.bytes())
            .await?
            .unwrap_err();
        assert!(error.is_timeout());
        Ok(())
    }

    #[test]
    fn test_colocated_client_creation() {
        let client = create_colocated_client();
        assert!(client.is_ok());
    }

    #[test]
    fn test_internet_client_creation() {
        let client = create_internet_client();
        assert!(client.is_ok());
    }
}
