use super::{Model, Result};
use crate::stream::Load;
use sha2::{Digest, Sha256};
use std::io::Write;
use std::path::Path;
use std::sync::Mutex;
use tempfile::{NamedTempFile, TempPath};

#[derive(Default)]
pub(super) struct Job {
    load: Load,
    pending: Mutex<Option<TempPath>>,
}

impl Job {
    pub(super) fn cancel(&self) {
        self.load.cancel();
        self.pending.lock().unwrap().take();
    }

    pub(super) fn receive(
        &self,
        request: reqwest::RequestBuilder,
        model: &Model,
        dest: &Path,
        mut progress: impl FnMut(usize),
    ) -> Result<()> {
        let mut response = self
            .load
            .send(request)?
            .error_for_status()
            .map_err(|e| e.without_url().to_string())?;
        if response
            .content_length()
            .is_some_and(|len| len != model.size as u64)
        {
            return Err(format!("Неверный размер модели {}", model.name));
        }
        let folder = dest.parent().ok_or("Нет папки для моделей")?;
        let (mut file, temp) = NamedTempFile::new_in(folder)
            .map_err(|e| e.to_string())?
            .into_parts();
        {
            let mut slot = self.pending.lock().unwrap();
            if self.load.cancelled() {
                return Err("Загрузка отменена".into());
            }
            *slot = Some(temp);
        }
        let result = (|| {
            let mut digest = Sha256::new();
            let mut received = 0;
            while let Some(data) = self.load.chunk(&mut response).map_err(|e| e.to_string())? {
                if data.len() > model.size - received {
                    return Err("Превышен размер модели".to_string());
                }
                file.write_all(&data).map_err(|e| e.to_string())?;
                digest.update(&data);
                received += data.len();
                progress(received);
            }
            if received != model.size || format!("{:x}", digest.finalize()) != model.sha {
                return Err(format!(
                    "Контрольная сумма модели {} не совпала",
                    model.name
                ));
            }
            file.sync_all().map_err(|e| e.to_string())
        })();
        drop(file);
        let temp = self.pending.lock().unwrap().take();
        result?;
        temp.ok_or("Загрузка отменена")?
            .persist(dest)
            .map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read};
    use std::net::{TcpListener, TcpStream};
    use std::sync::{mpsc, Arc};
    use std::time::Duration;

    const ITEM: Model = Model {
        name: "test.bin",
        url: "",
        sha: "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
        size: 3,
    };

    fn server(data: &'static [u8]) -> (reqwest::RequestBuilder, mpsc::Receiver<TcpStream>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            sock.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            for line in BufReader::new(&sock).lines() {
                if line.unwrap().is_empty() {
                    break;
                }
            }
            sock.write_all(data).unwrap();
            let _ = tx.send(sock);
        });
        let http = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(12))
            .build()
            .unwrap();
        (http.get(format!("http://{addr}/weights")), rx)
    }

    #[test]
    fn disabled_studio_interrupts_headers_and_partial_weights() {
        for body in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join(ITEM.name);
            let job = Arc::new(Job::default());
            let (request, socket) = server(if body {
                b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\na"
            } else {
                b""
            });
            let pending = job.clone();
            let (changed, received) = mpsc::channel();
            let (done, result) = mpsc::channel();
            let worker = std::thread::spawn(move || {
                let r = pending.receive(request, &ITEM, &path, |n| changed.send(n).unwrap());
                done.send(r).unwrap();
            });
            let mut socket = socket.recv_timeout(Duration::from_secs(4)).unwrap();
            if body {
                assert_eq!(received.recv_timeout(Duration::from_secs(3)).unwrap(), 1);
                assert_eq!(dir.path().read_dir().unwrap().count(), 1);
            }
            job.cancel();
            assert!(result
                .recv_timeout(Duration::from_secs(3))
                .unwrap()
                .is_err());
            worker.join().unwrap();
            assert!(job.pending.lock().unwrap().is_none());
            assert_eq!(dir.path().read_dir().unwrap().count(), 0);
            let end = socket.read(&mut [0]);
            assert!(
                matches!(end, Ok(0))
                    || end.as_ref().is_err_and(|e| matches!(
                        e.kind(),
                        std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::ConnectionAborted
                    )),
                "{end:?}"
            );
        }
    }

    #[test]
    fn only_a_complete_verified_download_replaces_an_existing_model() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(ITEM.name);
        std::fs::write(&path, "old").unwrap();
        let job = Job::default();
        for response in [
            &b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 3\r\n\r\nabc"[..],
            b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nabcd",
            b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\nabd",
            b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\nabcd",
            b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\nab",
        ] {
            let (request, rx) = server(response);
            drop(rx);
            assert!(job.receive(request, &ITEM, &path, |_| {}).is_err());
            assert_eq!(std::fs::read(&path).unwrap(), b"old");
            assert_eq!(dir.path().read_dir().unwrap().count(), 1);
        }
        let (request, _) = server(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\nabc");
        let mut size = 0;
        job.receive(request, &ITEM, &path, |n| size = n).unwrap();
        assert_eq!(size, 3);
        assert!(super::super::valid_file(&path, &ITEM));
        assert_eq!(dir.path().read_dir().unwrap().count(), 1);
    }
}
