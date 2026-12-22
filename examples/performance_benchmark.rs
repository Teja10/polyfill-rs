use polyfill_rs::ClobClient;
use std::time::{Duration, Instant};

async fn measure_multiple_runs<F, Fut, T>(name: &str, iterations: usize, mut f: F) -> Vec<Duration>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, Box<dyn std::error::Error>>>,
{
    let mut times = Vec::new();
    let mut successes = 0;

    println!("🔄 Running {} iterations of {}...", iterations, name);

    for i in 0..iterations {
        let start = Instant::now();
        match f().await {
            Ok(_) => {
                let duration = start.elapsed();
                times.push(duration);
                successes += 1;
                if i < 3 || i % 10 == 0 {
                    println!("  ✅ Run {}: {}", i + 1, format_duration(duration));
                }
            },
            Err(e) => {
                let duration = start.elapsed();
                println!(
                    "  ❌ Run {}: {} (error: {})",
                    i + 1,
                    format_duration(duration),
                    e
                );
                // Still record the time to failure
                times.push(duration);
            },
        }

        // Add small delay to avoid rate limiting
        if i < iterations - 1 {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    if !times.is_empty() {
        times.sort();
        let mean = times.iter().sum::<Duration>() / times.len() as u32;
        let median = times[times.len() / 2];
        let min = times[0];
        let max = times[times.len() - 1];

        // Calculate standard deviation
        let variance: f64 = times
            .iter()
            .map(|t| {
                let diff = t.as_nanos() as f64 - mean.as_nanos() as f64;
                diff * diff
            })
            .sum::<f64>()
            / times.len() as f64;
        let std_dev = Duration::from_nanos(variance.sqrt() as u64);

        println!("\n📊 {} Results:", name);
        println!(
            "   Mean: {} ± {}",
            format_duration(mean),
            format_duration(std_dev)
        );
        println!(
            "   Range: {} to {}",
            format_duration(min),
            format_duration(max)
        );
        println!("   Median: {}", format_duration(median));
        println!(
            "   Success rate: {}/{} ({:.1}%)",
            successes,
            iterations,
            (successes as f64 / iterations as f64) * 100.0
        );
    }

    times
}

fn format_duration(d: Duration) -> String {
    let nanos = d.as_nanos();
    if nanos < 1_000 {
        format!("{} ns", nanos)
    } else if nanos < 1_000_000 {
        format!("{:.1} µs", nanos as f64 / 1_000.0)
    } else if nanos < 1_000_000_000 {
        format!("{:.1} ms", nanos as f64 / 1_000_000.0)
    } else {
        format!("{:.3} s", nanos as f64 / 1_000_000_000.0)
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("🚀 Real-World Polymarket Performance Benchmark");
    println!("==============================================");
    println!("This benchmark measures actual API performance including:");
    println!("- Network latency and I/O");
    println!("- Real market data parsing");
    println!("Every request is public, so it needs no API credentials.");
    println!();

    let client = ClobClient::new("https://clob.polymarket.com");
    let http = client.http_client();

    // Note: Pre-warming reduces variance but doesn't improve average speed
    // Using default client (Client::new()) is faster than optimized client

    // Test 1: Market Data Fetching
    println!("\n📊 Test 1: Market Data Fetching & Parsing");
    println!("=========================================");

    let market_times = measure_multiple_runs("Market Data Fetch", 10, || async {
        // Use raw HTTP call to avoid type parsing issues for benchmarking
        let response = http
            .get(format!(
                "{}/sampling-markets?next_cursor=MA==",
                client.base_url
            ))
            .send()
            .await
            .map_err(|e| {
                Box::new(std::io::Error::other(e.to_string())) as Box<dyn std::error::Error>
            })?;

        let json: serde_json::Value = response.json().await.map_err(|e| {
            Box::new(std::io::Error::other(e.to_string())) as Box<dyn std::error::Error>
        })?;

        // Just verify we got data
        if json["data"].as_array().is_some() {
            Ok(json)
        } else {
            Err(Box::new(std::io::Error::other("Invalid response")) as Box<dyn std::error::Error>)
        }
    })
    .await;

    // Test 2: Simplified markets
    println!("\n📝 Test 2: Simplified Markets");
    println!("==============================");

    let simplified_times = measure_multiple_runs("Simplified Markets", 10, || async {
        // Use raw HTTP call to avoid type parsing issues for benchmarking
        let response = http
            .get(format!(
                "{}/simplified-markets?next_cursor=MA==",
                client.base_url
            ))
            .send()
            .await
            .map_err(|e| {
                Box::new(std::io::Error::other(e.to_string())) as Box<dyn std::error::Error>
            })?;

        let json: serde_json::Value = response.json().await.map_err(|e| {
            Box::new(std::io::Error::other(e.to_string())) as Box<dyn std::error::Error>
        })?;

        // Just verify we got data
        if json["data"].as_array().is_some() {
            Ok(json)
        } else {
            Err(Box::new(std::io::Error::other("Invalid response")) as Box<dyn std::error::Error>)
        }
    })
    .await;

    // Test 3: Multiple Market Data Requests (batch performance)
    println!("\n🔄 Test 3: Batch Market Operations");
    println!("==================================");

    let batch_times = measure_multiple_runs("Batch Market Requests", 3, || async {
        // Make two sequential requests to test connection reuse
        let response1 = http
            .get(format!(
                "{}/sampling-markets?next_cursor=MA==",
                client.base_url
            ))
            .send()
            .await
            .map_err(|e| {
                Box::new(std::io::Error::other(e.to_string())) as Box<dyn std::error::Error>
            })?;

        let json1: serde_json::Value = response1.json().await.map_err(|e| {
            Box::new(std::io::Error::other(e.to_string())) as Box<dyn std::error::Error>
        })?;

        let response2 = http
            .get(format!(
                "{}/simplified-markets?next_cursor=MA==",
                client.base_url
            ))
            .send()
            .await
            .map_err(|e| {
                Box::new(std::io::Error::other(e.to_string())) as Box<dyn std::error::Error>
            })?;

        let json2: serde_json::Value = response2.json().await.map_err(|e| {
            Box::new(std::io::Error::other(e.to_string())) as Box<dyn std::error::Error>
        })?;

        // Count markets
        let count1 = json1["data"].as_array().map(|a| a.len()).unwrap_or(0);
        let count2 = json2["data"].as_array().map(|a| a.len()).unwrap_or(0);

        Ok(count1 + count2)
    })
    .await;

    // Summary
    println!("\n📈 BENCHMARK SUMMARY");
    println!("===================");

    if !market_times.is_empty() {
        let market_mean = market_times.iter().sum::<Duration>() / market_times.len() as u32;
        println!("📊 Market Data Fetch: {}", format_duration(market_mean));
    }

    if !simplified_times.is_empty() {
        let simplified_mean =
            simplified_times.iter().sum::<Duration>() / simplified_times.len() as u32;
        println!(
            "📝 Simplified Markets: {}",
            format_duration(simplified_mean)
        );
    }

    if !batch_times.is_empty() {
        let batch_mean = batch_times.iter().sum::<Duration>() / batch_times.len() as u32;
        println!("🔄 Batch Operations: {}", format_duration(batch_mean));
    }

    println!("\n💡 INTERPRETATION:");
    println!("- These times include network latency (typically 50-200ms)");
    println!("- Market data includes JSON parsing and deserialization");
    println!("- Results will vary based on network conditions and API load");

    Ok(())
}
