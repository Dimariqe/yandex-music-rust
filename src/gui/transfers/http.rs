use super::Ticket;
use bytes::{Buf as _, Bytes};
use std::io::{self, Read};

pub(super) struct Incoming<'a> {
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
            let Some(chunk) = self.ticket.load.chunk(&mut self.response)? else {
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
        let response = self.load.response(url)?;
        Ok(Incoming {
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
