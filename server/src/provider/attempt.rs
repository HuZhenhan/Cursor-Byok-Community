//! Sends one Provider HTTP attempt without applying retry policy.

use std::time::Duration;

use tokio_util::sync::CancellationToken;

use crate::{Error, Result};

use super::CallRecorder;

/// 等上游响应头的上限（不含上传请求体的时间）。
///
/// 卡死的上游连接会一直占着这一轮，而 Cursor 客户端等不到内容就会取消整个回合，
/// 任务直接断掉。近 7 天首字节 p90 是 32 秒、p99 是 48.8 秒，所以 60 秒还没响应头的
/// 请求只可能是卡住了：把它变成本轮的可重试失败，交给 `model_retry` 立刻重发。
const RESPONSE_HEADERS_TIMEOUT: Duration = Duration::from_secs(60);

/// 估算上传请求体耗时的最低吞吐：36 MB 的会话经本机 TUN 代理实测要 25–45 秒。
///
/// 请求体上传也发生在 `send()` 里，如果不把这部分算进预算，大请求会在上传完成前
/// 被超时掐断，中转站记为 `client_gone`。
const MIN_UPLOAD_BYTES_PER_SECOND: u64 = 512 * 1024;

/// 按请求体大小给等响应头留出上传时间：36 MB 的请求从 60 秒放宽到约 130 秒。
fn response_headers_timeout(body_bytes: usize) -> Duration {
    let upload = Duration::from_secs(body_bytes as u64 / MIN_UPLOAD_BYTES_PER_SECOND);
    RESPONSE_HEADERS_TIMEOUT + upload
}

#[derive(Debug)]
pub(crate) enum Attempt {
    Response(reqwest::Response),
    Cancelled,
}

/// 请求体序列化后的字节数，用来按体积放宽等响应头的超时。
pub(crate) fn json_body_bytes(body: &serde_json::Value) -> usize {
    serde_json::to_vec(body).map_or(0, |bytes| bytes.len())
}

pub(crate) async fn send_once<F>(
    label: &str,
    body_bytes: usize,
    build: F,
    cancellation: &CancellationToken,
    recorder: Option<&CallRecorder>,
) -> Result<Attempt>
where
    F: FnOnce() -> reqwest::RequestBuilder,
{
    let timeout = response_headers_timeout(body_bytes);
    let response = tokio::select! {
        _ = cancellation.cancelled() => return Ok(Attempt::Cancelled),
        response = tokio::time::timeout(timeout, build().send()) => response,
    };
    let response = match response {
        Ok(response) => response?,
        Err(_) => {
            return Err(Error::Provider(format!(
                "{label} did not return response headers within {} seconds",
                timeout.as_secs()
            )))
        }
    };
    if let Some(recorder) = recorder {
        recorder
            .response_headers(response.status().as_u16())
            .await?;
    }
    if response.status().is_success() {
        return Ok(Attempt::Response(response));
    }
    let status = response.status();
    let bytes = tokio::select! {
        _ = cancellation.cancelled() => return Ok(Attempt::Cancelled),
        bytes = response.bytes() => bytes,
    }?;
    Err(Error::Provider(format!(
        "{label} {status}: {}",
        String::from_utf8_lossy(&bytes)
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    async fn server(response: &'static [u8]) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0_u8; 1024];
            let _ = socket.read(&mut request).await;
            socket.write_all(response).await.unwrap();
        });
        format!("http://{address}")
    }

    #[tokio::test]
    async fn non_success_status_is_one_failed_attempt() {
        let url =
            server(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 4\r\n\r\ndown").await;
        let client = reqwest::Client::new();
        let error = send_once("test", 0, || client.get(&url), &CancellationToken::new(), None)
            .await
            .unwrap_err();
        assert!(
            matches!(error, Error::Provider(message) if message.contains("503") && message.contains("down"))
        );
    }

    #[tokio::test]
    async fn response_body_transport_failure_is_one_failed_attempt() {
        let url =
            server(b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 100\r\n\r\nshort").await;
        let client = reqwest::Client::new();
        let error = send_once("test", 0, || client.get(&url), &CancellationToken::new(), None)
            .await
            .unwrap_err();
        assert!(matches!(error, Error::Http(_)));
    }

    #[test]
    fn response_headers_timeout_grows_with_request_body() {
        assert_eq!(response_headers_timeout(346), Duration::from_secs(60));
        // 36 MB 的会话：上传预算约 70 秒，总预算约 130 秒。
        let large = response_headers_timeout(36 * 1024 * 1024).as_secs();
        assert!((128..=132).contains(&large), "{large}");
    }

    #[tokio::test]
    async fn request_transport_failure_is_one_failed_attempt() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        let url = format!("http://{address}");
        let client = reqwest::Client::new();
        let error = send_once("test", 0, || client.get(&url), &CancellationToken::new(), None)
            .await
            .unwrap_err();
        assert!(matches!(error, Error::Http(_)));
    }
}
