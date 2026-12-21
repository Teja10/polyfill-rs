use criterion::{black_box, criterion_group, criterion_main, Criterion};
use polyfill_rs::{ClobClient, OrderArgs, OrderOptions, OrderProtocol, Side, Wallet};
use rust_decimal_macros::dec;
use tokio::runtime::Runtime;

// Benchmark: Real network request to get simplified markets
fn benchmark_real_simplified_markets(c: &mut Criterion) {
    let rt = Runtime::new().unwrap();

    c.bench_function("real_fetch_simplified_markets", |b| {
        b.iter(|| {
            rt.block_on(async {
                let client = ClobClient::new("https://clob.polymarket.com");

                // This is the real network request + JSON parsing
                let result = client.get_sampling_simplified_markets(None).await;
                black_box(result)
            })
        })
    });
}

// Benchmark: Real network request to get full markets
fn benchmark_real_markets(c: &mut Criterion) {
    let rt = Runtime::new().unwrap();

    c.bench_function("real_fetch_markets", |b| {
        b.iter(|| {
            rt.block_on(async {
                let client = ClobClient::new("https://clob.polymarket.com");

                // This is the real network request + JSON parsing
                let result = client.get_sampling_markets(None).await;
                black_box(result)
            })
        })
    });
}

// Benchmark EIP-712 signing with complete local market settings; never submit the order.
fn benchmark_real_order_creation(c: &mut Criterion) {
    let Ok(private_key) = std::env::var("POLYMARKET_PRIVATE_KEY") else {
        println!("Skipping order creation benchmark - no POLYMARKET_PRIVATE_KEY env var");
        return;
    };
    let Ok(client) = ClobClient::with_l1_headers(
        "https://clob.polymarket.com",
        &private_key,
        137,
        Wallet::Eoa,
    ) else {
        tracing::error!("Skipping order creation benchmark - invalid POLYMARKET_PRIVATE_KEY");
        return;
    };
    let rt = Runtime::new().expect("Benchmark requires a Tokio runtime");
    let order_args = OrderArgs::new("12345", dec!(0.75), dec!(100), Side::BUY);
    let options = OrderOptions {
        tick_size: Some(dec!(0.01)),
        minimum_order_size: Some(dec!(5)),
        ..OrderOptions::new(OrderProtocol::V2)
    };

    c.bench_function("real_create_order_eip712", |b| {
        b.iter(|| {
            let signed = rt
                .block_on(client.create_order(&order_args, 0, &options))
                .expect("Benchmark order must be signable");
            black_box(signed)
        })
    });
}

criterion_group!(
    network_benches,
    benchmark_real_simplified_markets,
    benchmark_real_markets,
    benchmark_real_order_creation
);
criterion_main!(network_benches);
