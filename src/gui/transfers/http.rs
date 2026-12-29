use super::Ticket;
use bytes::{Buf as _, Bytes};
use std::io::{self, Read};
use std::time::Duration;

pub(super) struct Client {
    http: reqwest::Client,
    runtime: tokio::runtime::Runtime,
}

impl Client {
    fn new() -> Result<Self, String> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| e.to_string())?;
        let http = reqwest::Client::builder()
            .user_agent("Yandex-Music-API")
            .connect_timeout(Duration::from_secs(10))
            .read_timeout(Duration::from_secs(30))
            .gzip(true)
            .build()
            .map_err(|e| e.to_string())?;
        Ok(Self { http, runtime })
    }

    fn wait<T>(
        &self,
        ticket: &Ticket,
        request: impl std::future::Future<Output = reqwest::Result<T>>,
    ) -> io::Result<T> {
        if ticket.cancelled() {
            return Err(io::ErrorKind::ConnectionAborted.into());
        }
        self.runtime.block_on(futures_lite::future::or(
            async {
                ticket.wake.notified().await;
                Err(io::ErrorKind::ConnectionAborted.into())
            },
            async { request.await.map_err(|e| io::Error::other(e.without_url())) },
        ))
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        if let Some(Ok(client)) = self.client.take() {
            client.runtime.shutdown_background();
        }
    }
}

pub(super) struct Incoming<'a> {
    client: &'a Client,
    ticket: &'a Ticket,
    response: reqwest::Response,
    data: Bytes,
}

impl Incoming<'_> {
    pub fn content_length(&self) -> Option<u64> {
        self.response.content_length()
    }
}

impl Read for Incoming<'_> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        while self.data.is_empty() {
            let Some(chunk) = self.client.wait(self.ticket, self.response.chunk())? else {
                return Ok(0);
            };
            self.data = chunk;
        }
        let count = out.len().min(self.data.len());
        self.data.copy_to_slice(&mut out[..count]);
        Ok(count)
    }
}

impl Ticket {
    pub(super) fn open(&self, url: &str) -> Result<Incoming<'_>, String> {
        self.check()?;
        let client = self
            .client
            .get_or_init(Client::new)
            .as_ref()
            .map_err(Clone::clone)?;
        let response = client
            .wait(self, async { client.http.get(url).send().await })
            .map_err(|e| format!("сеть: {e}"))?;
        if !response.status().is_success() {
            return Err(format!("HTTP {}", response.status()));
        }
        Ok(Incoming {
            client,
            ticket: self,
            response,
            data: Bytes::new(),
        })
    }

    pub(super) fn cover(&self, url: &str) -> Option<Vec<u8>> {
        const MAX: u64 = 8 << 20;
        let resp = self.open(url).ok()?;
        if resp.content_length().is_some_and(|n| n > MAX) {
            return None;
        }
        let mut bytes = Vec::new();
        resp.take(MAX + 1).read_to_end(&mut bytes).ok()?;
        (bytes.len() as u64 <= MAX && image::guess_format(&bytes).is_ok()).then_some(bytes)
    }
}
