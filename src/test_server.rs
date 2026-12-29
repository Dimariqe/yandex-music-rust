use crate::api::Api;
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::time::{Duration, Instant};

pub(crate) struct Server(TcpListener);

pub(crate) struct Request {
    pub method: String,
    pub path: String,
    pub body: String,
    socket: TcpStream,
}

impl Server {
    pub fn new() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        Self(listener)
    }

    pub fn api(&self) -> Api {
        Api::local(self.0.local_addr().unwrap())
    }

    pub fn request(&self) -> Request {
        let limit = Duration::from_secs(5);
        let deadline = Instant::now() + limit;
        let socket = loop {
            match self.0.accept() {
                Ok((socket, _)) => break socket,
                Err(e) if e.kind() == ErrorKind::WouldBlock && Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(e) => panic!("missing local request: {e}"),
            }
        };
        socket.set_nonblocking(false).unwrap();
        socket.set_read_timeout(Some(limit)).unwrap();
        socket.set_write_timeout(Some(limit)).unwrap();
        let mut reader = BufReader::new(&socket);
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let mut parts = line.split_whitespace();
        let method = parts.next().unwrap().to_string();
        let path = parts.next().unwrap().to_string();
        let mut length = 0;
        loop {
            line.clear();
            assert!(reader.read_line(&mut line).unwrap() > 0);
            if line.trim().is_empty() {
                break;
            }
            let header = line.to_ascii_lowercase();
            assert!(!header.starts_with("authorization:"));
            if let Some(n) = header.strip_prefix("content-length:") {
                length = n.trim().parse().unwrap();
            }
        }
        let mut bytes = vec![0; length];
        reader.read_exact(&mut bytes).unwrap();
        Request {
            method,
            path,
            body: String::from_utf8(bytes).unwrap(),
            socket,
        }
    }

    pub fn assert_idle(&self) {
        assert!(matches!(self.0.accept(), Err(e) if e.kind() == ErrorKind::WouldBlock));
    }
}

impl Request {
    pub fn respond(mut self, status: u16, text: &str) {
        write!(self.socket, "HTTP/1.1 {status} Result\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}", text.len()).unwrap();
    }

    pub fn expect_closed(mut self) {
        match self.socket.read(&mut [0]) {
            Ok(0) => {}
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted
                ) => {}
            other => panic!("stale connection {other:?}"),
        }
    }
}
