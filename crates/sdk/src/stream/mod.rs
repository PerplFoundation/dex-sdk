mod raw;
pub use raw::*;

mod trade;
pub use trade::*;

/// The public Monad testnet endpoint the stream tests read live blocks from.
///
/// It rate-limits per IP, and CI shares one, so the tests take turns on it
/// rather than compete, and each stays well under the limit: the raw stream
/// makes three calls per block it checks, and polls at the block time rather
/// than faster than one can arrive.
#[cfg(test)]
pub(crate) mod public_rpc {
    use std::time::Duration;

    use alloy::{
        providers::{Provider, ProviderBuilder},
        rpc::client::RpcClient,
        transports::layers::{RetryBackoffLayer, ThrottleLayer},
    };
    use tokio::sync::{Mutex, MutexGuard};

    const URL: &str = "https://testnet-rpc.monad.xyz";
    /// Requests per second one test may make; two in flight would be double.
    const REQUESTS_PER_SECOND: u32 = 10;
    /// Monad testnet block time, roughly: the shortest wait that could find
    /// a new block.
    const POLL_INTERVAL: Duration = Duration::from_millis(500);

    static TURN: Mutex<()> = Mutex::const_new(());

    /// A throttled provider on the endpoint, held together with the turn it
    /// took: drop both when done so the next test may go.
    pub(crate) async fn provider() -> (MutexGuard<'static, ()>, impl Provider + Clone) {
        let turn = TURN.lock().await;
        let client = RpcClient::builder()
            .layer(ThrottleLayer::new(REQUESTS_PER_SECOND))
            // A rate-limited reply is retried after a second, not a tenth: the
            // limit is per second, so a shorter wait just hits it again
            .layer(RetryBackoffLayer::new(10, 1_000, 100))
            .connect(URL)
            .await
            .expect("public testnet RPC");
        client.set_poll_interval(POLL_INTERVAL);
        (turn, ProviderBuilder::new().connect_client(client))
    }
}
