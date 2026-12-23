//! Small HTTP helpers shared by the cloud provider adapters.
#![cfg(feature = "gateway")]

/// Bridge a sync trait method to an async HTTP client. The holder runs a
/// multi-thread runtime, so `block_in_place` is safe; outside a runtime
/// (tests) we build a small one.
pub(crate) fn block_on<F: std::future::Future>(future: F) -> F::Output {
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => tokio::task::block_in_place(|| handle.block_on(future)),
        Err(_) => tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("build provider runtime")
            .block_on(future),
    }
}

/// The client every provider call goes through. A call waits on it (the
/// engines block), so a provider that takes the connection and then says
/// nothing must fail: without limits it stopped the call's barge-in and its
/// hang-up check for as long as the provider liked.
pub(crate) fn client() -> reqwest::Client {
    limited(std::time::Duration::from_secs(5), std::time::Duration::from_secs(20))
}

/// `quiet` is the longest wait for more bytes, not a cap on a whole answer.
fn limited(connect: std::time::Duration, quiet: std::time::Duration) -> reqwest::Client {
    reqwest::Client::builder()
        .connect_timeout(connect)
        .read_timeout(quiet)
        .build()
        .expect("build provider client")
}

/// Cap an error body so a giant HTML error page cannot flood the logs.
pub(crate) fn truncate(text: &str) -> String {
    const MAX: usize = 200;
    match text.char_indices().nth(MAX) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn an_error_page_in_any_language_is_cut_and_not_a_panic() {
        assert_eq!(truncate("short"), "short");
        let page = "エラー".repeat(500);
        assert_eq!(truncate(&page).chars().count(), 201);
    }

    /// A provider that accepts the request and never answers fails the
    /// request instead of holding the call.
    #[tokio::test]
    async fn a_silent_provider_fails_in_time() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/speak", listener.local_addr().unwrap());
        let started = Instant::now();
        let client = limited(Duration::from_secs(1), Duration::from_millis(200));
        let error = client.get(url).send().await.unwrap_err();
        assert!(error.is_timeout(), "{error}");
        assert!(started.elapsed() < Duration::from_secs(5));
        drop(listener);
    }
}
