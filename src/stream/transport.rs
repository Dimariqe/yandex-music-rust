use super::{Buf, State, Storage, REPLACEMENT_LIMIT, STALL};
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, Instant};
use tokio::runtime::Runtime;
use tokio::sync::Notify;

fn runtime() -> Result<&'static Runtime, String> {
    static HTTP: OnceLock<Result<Runtime, String>> = OnceLock::new();
    HTTP.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("media-http")
            .enable_all()
            .build()
            .map_err(|e| e.to_string())
    })
    .as_ref()
    .map_err(Clone::clone)
}

fn network_error(error: reqwest::Error) -> String {
    format!("сеть: {}", error.without_url())
}

#[derive(Default)]
pub(crate) struct Pending(Weak<Load>);

impl Pending {
    pub(crate) fn begin(&mut self) -> Arc<Load> {
        self.cancel();
        let load = Arc::new(Load::default());
        self.0 = Arc::downgrade(&load);
        load
    }

    pub(crate) fn cancel(&mut self) {
        if let Some(load) = std::mem::take(&mut self.0).upgrade() {
            load.cancel();
        }
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        self.cancel();
    }
}

pub(super) struct Transfer(Arc<Notify>);

impl Drop for Transfer {
    fn drop(&mut self) {
        self.0.notify_one();
    }
}

#[derive(Default)]
pub(crate) struct Load {
    cancelled: AtomicBool,
    wake: Arc<Notify>,
}

impl Load {
    #[cfg(test)]
    pub(crate) fn cancellation_flag(&self) -> &AtomicBool {
        &self.cancelled
    }

    pub(crate) fn cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    pub(crate) fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        self.wake.notify_one();
    }

    pub(crate) fn wait<T>(
        &self,
        work: impl std::future::Future<Output = Result<T, String>>,
    ) -> Result<T, String> {
        if self.cancelled() {
            return Err("Загрузка отменена".into());
        }
        runtime()?.block_on(futures_lite::future::or(
            async {
                self.wake.notified().await;
                Err("Загрузка отменена".into())
            },
            work,
        ))
    }

    fn client() -> Result<&'static reqwest::Client, String> {
        static CLIENT: OnceLock<Result<reqwest::Client, String>> = OnceLock::new();
        CLIENT
            .get_or_init(|| {
                reqwest::Client::builder()
                    .connect_timeout(Duration::from_secs(10))
                    .read_timeout(STALL)
                    .user_agent("Yandex-Music-API")
                    .gzip(true)
                    .build()
                    .map_err(network_error)
            })
            .as_ref()
            .map_err(Clone::clone)
    }

    pub(crate) fn metadata(
        &self,
        request: reqwest::blocking::RequestBuilder,
    ) -> Result<(reqwest::StatusCode, String), String> {
        self.response_text(request, 2 << 20)
    }

    pub(crate) fn response_text(
        &self,
        request: reqwest::blocking::RequestBuilder,
        limit: usize,
    ) -> Result<(reqwest::StatusCode, String), String> {
        self.wait(Self::get_text(request, limit))
    }

    pub(crate) async fn get_text(
        request: reqwest::blocking::RequestBuilder,
        limit: usize,
    ) -> Result<(reqwest::StatusCode, String), String> {
        let mut req = request.build().map_err(network_error)?;
        if req.method() != reqwest::Method::GET || req.body().is_some() {
            return Err("Ожидался запрос GET без тела".into());
        }
        let query = Self::client()?
            .get(req.url().clone())
            .headers(std::mem::take(req.headers_mut()))
            .timeout(STALL);
        Self::read_text(query, limit).await
    }

    fn post(request: reqwest::blocking::RequestBuilder) -> Result<reqwest::RequestBuilder, String> {
        let mut req = request.build().map_err(network_error)?;
        if req.method() != reqwest::Method::POST || req.body().is_some() {
            return Err("Ожидался запрос POST без тела".into());
        }
        Ok(Self::client()?
            .post(req.url().clone())
            .headers(std::mem::take(req.headers_mut()))
            .timeout(STALL))
    }

    pub(crate) fn post_json(
        &self,
        request: reqwest::blocking::RequestBuilder,
        body: &serde_json::Value,
    ) -> Result<(reqwest::StatusCode, String), String> {
        self.post_data(request, body, 2 << 20)
    }

    pub(crate) fn post_data(
        &self,
        request: reqwest::blocking::RequestBuilder,
        body: &serde_json::Value,
        limit: usize,
    ) -> Result<(reqwest::StatusCode, String), String> {
        self.wait(Self::read_text(Self::post(request)?.json(body), limit))
    }

    pub(crate) fn post_form(
        &self,
        request: reqwest::blocking::RequestBuilder,
        form: &[(&str, String)],
        limit: usize,
    ) -> Result<(reqwest::StatusCode, String), String> {
        self.wait(Self::read_text(Self::post(request)?.form(form), limit))
    }

    async fn read_text(
        query: reqwest::RequestBuilder,
        limit: usize,
    ) -> Result<(reqwest::StatusCode, String), String> {
        let mut response = query.send().await.map_err(network_error)?;
        let size = response.content_length().unwrap_or_default();
        if size > limit as u64 {
            return Err("Слишком большой ответ сервиса".into());
        }
        let mut text = Vec::with_capacity((size as usize).min(1 << 20));
        while let Some(chunk) = response.chunk().await.map_err(network_error)? {
            if text.len().saturating_add(chunk.len()) > limit {
                return Err("Слишком большой ответ сервиса".into());
            }
            text.extend_from_slice(&chunk);
        }
        let text = String::from_utf8(text)
            .unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned());
        Ok((response.status(), text))
    }

    pub(crate) fn send(
        &self,
        request: reqwest::RequestBuilder,
    ) -> Result<reqwest::Response, String> {
        self.wait(async { request.send().await.map_err(network_error) })
    }

    pub(crate) fn chunk(
        &self,
        response: &mut reqwest::Response,
    ) -> io::Result<Option<bytes::Bytes>> {
        self.wait(async { response.chunk().await.map_err(network_error) })
            .map_err(|error| {
                if self.cancelled() {
                    io::ErrorKind::ConnectionAborted.into()
                } else {
                    io::Error::other(error)
                }
            })
    }

    pub(crate) fn image(&self, url: &str, cap: usize) -> Result<Vec<u8>, String> {
        let request = Self::client()?.get(url).timeout(STALL);
        self.wait(async {
            let mut response = request.send().await.map_err(network_error)?
                .error_for_status().map_err(network_error)?;
            let length = response.content_length().unwrap_or_default();
            if length > cap as u64 {
                return Err("Слишком большая обложка".into());
            }
            let mut bytes = Vec::with_capacity((length as usize).min(256 << 10));
            while let Some(data) = response.chunk().await.map_err(network_error)? {
                if data.len() > cap - bytes.len() {
                    return Err("Слишком большая обложка".into());
                }
                bytes.extend_from_slice(&data);
            }
            Ok(bytes)
        })
    }

    pub(crate) fn response(&self, url: &str) -> Result<reqwest::Response, String> {
        let response = self.send(Self::client()?.get(url))?;
        if !response.status().is_success() {
            return Err(format!("HTTP {}", response.status()));
        }
        Ok(response)
    }

    pub(crate) fn open(&self, url: &str) -> Result<Arc<Buf>, String> {
        self.download(self.response(url)?, None)
    }

    pub(crate) fn download(
        &self,
        response: reqwest::Response,
        probe_until: Option<Instant>,
    ) -> Result<Arc<Buf>, String> {
        if self.cancelled() {
            return Err("Загрузка отменена".into());
        }
        let len = response.content_length();
        let state = State {
            probe_until,
            len,
            data: Storage::with_length(len).map_err(|e| e.to_string())?,
            ..Default::default()
        };
        let buf = Arc::new(Buf {
            replacement: probe_until.is_some(),
            state: state.into(),
            _transfer: Some(Transfer(self.wake.clone())),
            ..Default::default()
        });
        let owner = Arc::downgrade(&buf);
        let limit = buf.replacement.then_some(REPLACEMENT_LIMIT);
        let wake = self.wake.clone();
        let rt = runtime()?;
        rt.spawn_blocking(move || {
            let result = rt.block_on(futures_lite::future::or(
                async {
                    wake.notified().await;
                    Err("Загрузка отменена".to_string())
                },
                receive(&owner, response, limit),
            ));
            if let Some(buf) = owner.upgrade() {
                let mut state = buf.state.lock().unwrap();
                state.done = true;
                match result {
                    Ok(()) => {
                        state.len = Some(state.data.len());
                        buf.finished.get_or_init(|| std::mem::take(&mut state.data));
                    }
                    Err(e) => state.err = Some(e),
                }
                drop(state);
                buf.cv.notify_all();
            }
        });
        Ok(buf)
    }
}

async fn receive(
    owner: &Weak<Buf>,
    mut response: reqwest::Response,
    limit: Option<u64>,
) -> Result<(), String> {
    loop {
        let chunk = response.chunk().await.map_err(network_error)?;
        let Some(buf) = owner.upgrade() else {
            return Ok(());
        };
        let mut state = buf.state.lock().unwrap();
        let bytes = chunk.as_deref().unwrap_or_default();
        if chunk.is_some() && bytes.is_empty() {
            continue;
        }
        state.receive(bytes, limit).map_err(|e| match e.kind() {
            io::ErrorKind::UnexpectedEof => format!("сеть: {e}"),
            _ => e.to_string(),
        })?;
        drop(state);
        if chunk.is_none() {
            return Ok(());
        }
        buf.cv.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::mpsc;
    use std::thread;

    const PARTIAL: &[u8] =
        b"HTTP/1.1 200 OK\r\nContent-Length: 8388608\r\nConnection: close\r\n\r\nstart";

    fn server(prefix: &'static [u8]) -> (reqwest::RequestBuilder, mpsc::Receiver<TcpStream>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/synthetic", listener.local_addr().unwrap());
        let (send, receive) = mpsc::channel();
        thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            for line in BufReader::new(&socket).lines() {
                if line.unwrap().is_empty() {
                    break;
                }
            }
            socket.write_all(prefix).unwrap();
            send.send(socket).unwrap();
        });
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        (http.get(url), receive)
    }

    fn assert_closed(mut socket: TcpStream) {
        match socket.read(&mut [0]) {
            Ok(0) => {}
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionAborted
                ) => {}
            r => panic!("socket still in use: {r:?}"),
        }
    }

    fn start(request: reqwest::RequestBuilder, load: &Load) -> (Arc<Buf>, super::super::Reader) {
        let response = load.send(request).unwrap();
        let buf = load.download(response, None).unwrap();
        let mut reader = buf.reader();
        let mut bytes = [0; 5];
        reader.read_exact(&mut bytes).unwrap();
        assert_eq!(&bytes, b"start");
        (buf, reader)
    }

    #[test]
    fn discarded_stream_releases_its_buffer_and_socket_before_the_server_responds_again() {
        let (request, server) = server(PARTIAL);
        let (buf, reader) = start(request, &Load::default());
        let weak = Arc::downgrade(&buf);
        let socket = server.recv_timeout(Duration::from_secs(3)).unwrap();
        std::thread::sleep(Duration::from_millis(40));
        drop(reader);
        drop(buf);
        let until = Instant::now() + Duration::from_secs(1);
        while weak.strong_count() > 0 && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(weak.strong_count(), 0);
        assert_closed(socket);
    }

    #[test]
    fn replacing_an_open_request_wakes_the_header_waiter_and_cancels_the_old_connection() {
        let mut pending = Pending::default();
        for _ in 0..4 {
            let (request, server) = server(b"");
            let load = pending.begin();
            let job = thread::spawn(move || load.send(request));
            let socket = server.recv_timeout(Duration::from_secs(4)).unwrap();
            let current = pending.begin();
            assert_closed(socket);
            assert!(job.join().unwrap().is_err());
            assert!(!current.cancelled());
            pending.cancel();
            assert!(current.cancelled());
        }
    }

    #[test]
    fn cancelling_a_probe_wakes_the_decoder_before_the_server_sends_the_rest() {
        let mut pending = Pending::default();
        let load = pending.begin();
        let (request, server) = server(PARTIAL);
        let (buf, mut reader) = start(request, &load);
        let socket = server.recv_timeout(Duration::from_secs(3)).unwrap();
        let (send, receive) = mpsc::channel();
        let job = thread::spawn(move || {
            send.send(reader.read_exact(&mut [0])).unwrap();
        });
        pending.cancel();
        assert!(receive
            .recv_timeout(Duration::from_secs(2))
            .unwrap()
            .is_err());
        assert_closed(socket);
        job.join().unwrap();
        assert!(buf.failed() && !buf.complete());
    }

    #[test]
    fn reusing_a_slot_keeps_the_accepted_response_and_other_readers_alive() {
        let mut pending = Pending::default();
        let load = pending.begin();
        let (request, server) =
            server(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\nstart");
        let (buf, mut reader) = start(request, &load);
        let mut socket = server.recv_timeout(Duration::from_secs(3)).unwrap();
        drop(load);
        let other = pending.begin();
        pending.cancel();
        assert!(other.cancelled());
        socket.write_all(b"later").unwrap();
        let mut tail = Vec::new();
        reader.read_to_end(&mut tail).unwrap();
        assert_eq!(tail, b"later");
        let mut all = Vec::new();
        buf.reader().read_to_end(&mut all).unwrap();
        assert_eq!(all, b"startlater");
        assert!(buf.complete());
    }

    #[test]
    fn cancelling_metadata_closes_the_socket_before_and_after_the_headers() {
        for prefix in [b"".as_slice(), PARTIAL] {
            let (request, server) = server(prefix);
            let url = request.build().unwrap().url().clone();
            let load = Arc::new(Load::default());
            let task = load.clone();
            let job = thread::spawn(move || {
                let http = reqwest::blocking::Client::builder()
                    .no_proxy()
                    .build()
                    .unwrap();
                task.metadata(http.get(url))
            });
            let socket = server.recv_timeout(Duration::from_secs(3)).unwrap();
            load.cancel();
            assert_closed(socket);
            assert!(job.join().unwrap().is_err());
        }
    }

    #[test]
    fn metadata_preserves_query_client_headers_and_http_status_without_leaking_to_the_body_request()
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/synthetic", listener.local_addr().unwrap());
        let job = thread::spawn(move || {
            for i in 0..2 {
                let (mut socket, _) = listener.accept().unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                let mut lines = BufReader::new(&socket).lines().map(Result::unwrap);
                let path = lines.next().unwrap();
                let headers = lines
                    .take_while(|line| !line.is_empty())
                    .collect::<Vec<_>>()
                    .join("\n")
                    .to_lowercase();
                if i == 0 {
                    assert_eq!(path, "GET /synthetic?part=a%2Bb HTTP/1.1");
                    assert!(headers.contains("x-test-client: sample"));
                    socket.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 4\r\nConnection: close\r\n\r\nnone").unwrap();
                } else {
                    assert_eq!(path, "GET /synthetic HTTP/1.1");
                    assert!(!headers.contains("x-test-client"));
                    socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\ndata").unwrap();
                }
            }
        });
        let http = reqwest::blocking::Client::builder()
            .no_proxy()
            .build()
            .unwrap();
        let load = Load::default();
        let (status, data) = load
            .metadata(
                http.get(&url)
                    .query(&[("part", "a+b")])
                    .header("X-Test-Client", "sample"),
            )
            .unwrap();
        assert_eq!(status, reqwest::StatusCode::NOT_FOUND);
        assert_eq!(data, "none");
        let buf = load.open(&url).unwrap();
        let mut bytes = Vec::new();
        buf.reader().read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, b"data");
        job.join().unwrap();
    }

    #[test]
    fn truncated_response_reports_failure_after_buffered_bytes() {
        let (request, server) = server(PARTIAL);
        let (buf, mut reader) = start(request, &Load::default());
        drop(server.recv_timeout(Duration::from_secs(3)).unwrap());
        assert!(reader.read_exact(&mut [0]).is_err());
        assert!(buf.failed());
        let mut bytes = [0; 5];
        buf.reader().read_exact(&mut bytes).unwrap();
        assert_eq!(&bytes, b"start");
    }
}
