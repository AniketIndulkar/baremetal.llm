//! The DSP's services beside the audio ones: which there are, and questions to
//! them (QMI messages in QRTR packets, on GLINK's `IPCRTR` channel).

use alloc::collections::VecDeque;
use alloc::vec::Vec;

use crate::bytes::{u16_at, u32_at};
use crate::glink;

const DATA: u32 = 1;
const NEW_SERVER: u32 = 4;
const DEL_SERVER: u32 = 5;
const RESUME: u32 = 7;
const US: u32 = 1;
/// Our one client's port.
const PORT: u32 = 0x4001;
const MAX_SERVERS: usize = 64;
const MAX_WAITING: usize = 16;

const REQUEST: u8 = 0;
const RESPONSE: u8 = 2;
/// A QMI message's kind, transaction, number and length.
const QMI_HEADER: usize = 7;
const RESULT: u8 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Server {
    pub service: u32,
    /// The version in the low byte, the instance above it.
    pub instance: u32,
    node: u32,
    port: u32,
}

#[derive(Debug, Default)]
pub struct Router {
    servers: Vec<Server>,
    inbox: VecDeque<Vec<u8>>,
    outbox: VecDeque<Vec<u8>>,
}

struct Packet<'a> {
    kind: u32,
    from: (u32, u32),
    to_port: u32,
    confirm: bool,
    data: &'a [u8],
}

/// Both forms of the header: 32 bytes of words, or 16 and options.
fn parse(p: &[u8]) -> Option<Packet<'_>> {
    let (kind, from, to_port, confirm, size, header) = match *p.first()? {
        1 => {
            let w = |i: usize| u32_at(p, 4 * i);
            (w(1)?, (w(2)?, w(3)?), w(7)?, w(4)? != 0, w(5)?, 32)
        }
        3 => {
            let h = |at: usize| u16_at(p, at).map(u32::from);
            let options = usize::from(*p.get(3)?) * 4;
            (
                u32::from(*p.get(1)?),
                (h(8)?, h(10)?),
                h(14)?,
                p.get(2)? & 1 != 0,
                u32_at(p, 4)?,
                16 + options,
            )
        }
        _ => return None,
    };
    let data = p.get(header..header.checked_add(size as usize)?)?;
    Some(Packet {
        kind,
        from,
        to_port,
        confirm,
        data,
    })
}

fn packet(kind: u32, to: (u32, u32), data: &[u8]) -> Vec<u8> {
    let size = data.len() as u32;
    let words = [1, kind, US, PORT, 0, size, to.0, to.1];
    let mut out: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    out.extend_from_slice(data);
    out.resize(out.len().next_multiple_of(4), 0);
    out
}

impl Router {
    pub fn servers(&self) -> &[Server] {
        &self.servers
    }

    pub fn find(&self, service: u32) -> Option<Server> {
        self.servers.iter().find(|s| s.service == service).copied()
    }

    /// Takes one packet from the DSP.
    pub fn take(&mut self, data: &[u8]) {
        if let Some(hello) = glink::qrtr_answer(data) {
            return self.outbox.push_back(hello.to_vec());
        }
        let Some(p) = parse(data) else { return };
        let word = |i: usize| u32_at(p.data, 4 * i).unwrap_or(0);
        let server = Server {
            service: word(1),
            instance: word(2),
            node: word(3),
            port: word(4),
        };
        match p.kind {
            NEW_SERVER | DEL_SERVER => {
                self.servers.retain(|s| *s != server);
                if p.kind == NEW_SERVER && self.servers.len() < MAX_SERVERS {
                    self.servers.push(server);
                }
            }
            DATA if p.to_port == PORT => {
                if self.inbox.len() < MAX_WAITING {
                    self.inbox.push_back(p.data.to_vec());
                }
                if p.confirm {
                    let mut resume = Vec::new();
                    for w in [RESUME, US, PORT, 0, 0] {
                        resume.extend_from_slice(&u32::to_le_bytes(w));
                    }
                    self.outbox.push_back(packet(RESUME, p.from, &resume));
                }
            }
            _ => {}
        }
    }

    /// What waits to be sent, first come first.
    pub fn next_out(&self) -> Option<&[u8]> {
        self.outbox.front().map(Vec::as_slice)
    }

    pub fn sent(&mut self) {
        self.outbox.pop_front();
    }

    /// Asks a service: `fields` are its message's.
    pub fn ask(&mut self, to: Server, transaction: u16, message: u16, fields: &[(u8, &[u8])]) {
        let mut body = Vec::new();
        for (kind, value) in fields {
            body.push(*kind);
            body.extend_from_slice(&(value.len() as u16).to_le_bytes());
            body.extend_from_slice(value);
        }
        let mut data = alloc::vec![REQUEST];
        for v in [transaction, message, body.len() as u16] {
            data.extend_from_slice(&v.to_le_bytes());
        }
        data.extend_from_slice(&body);
        self.outbox
            .push_back(packet(DATA, (to.node, to.port), &data));
    }

    /// The answer to that question, if it has come: 0, or the service's error.
    pub fn answer(&mut self, transaction: u16, message: u16) -> Option<u32> {
        while let Some(m) = self.inbox.pop_front() {
            let ours = m.first() == Some(&RESPONSE)
                && u16_at(&m, 1) == Some(transaction)
                && u16_at(&m, 3) == Some(message);
            if ours {
                return Some(result(&m).unwrap_or(u32::MAX));
            }
        }
        None
    }
}

/// The result field of a response: 0 if it went well, else what was wrong.
fn result(m: &[u8]) -> Option<u32> {
    let mut at = QMI_HEADER;
    while let Some(len) = u16_at(m, at + 1) {
        if m[at] == RESULT {
            let (failed, why) = (u16_at(m, at + 3)?, u16_at(m, at + 5)?);
            return Some(u32::from(failed) << 16 | u32::from(why));
        }
        at += 3 + usize::from(len);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn from_dsp(kind: u32, to_port: u32, confirm: u32, data: &[u8]) -> Vec<u8> {
        let words = [1, kind, 5, 9, confirm, data.len() as u32, US, to_port];
        let mut out: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        out.extend_from_slice(data);
        out
    }
    fn words(w: &[u32]) -> Vec<u8> {
        w.iter().flat_map(|w| w.to_le_bytes()).collect()
    }

    #[test]
    fn a_service_is_found_asked_and_answers() {
        let mut r = Router::default();
        let new = words(&[NEW_SERVER, 0x301, 1, 5, 9]);
        r.take(&from_dsp(NEW_SERVER, 0xffff_fffe, 0, &new));
        r.take(&from_dsp(NEW_SERVER, 0xffff_fffe, 0, &new));
        assert_eq!(r.servers().len(), 1);
        let s = r.find(0x301).unwrap();
        r.ask(s, 7, 0x21, &[(1, &[2, 0, 0, 0])]);
        let out = r.next_out().unwrap();
        assert_eq!(&out[..32], words(&[1, DATA, US, PORT, 0, 14, 5, 9]));
        assert_eq!(out[32..46], [0, 7, 0, 0x21, 0, 7, 0, 1, 4, 0, 2, 0, 0, 0]);
        assert_eq!(out.len() % 4, 0);
        r.sent();
        assert_eq!(r.answer(7, 0x21), None);
        // Another transaction's answer is not ours.
        let other = [2, 6, 0, 0x21, 0, 7, 0, 2, 4, 0, 0, 0, 0, 0];
        r.take(&from_dsp(DATA, PORT, 0, &other));
        assert_eq!(r.answer(7, 0x21), None);
        let good = [2, 7, 0, 0x21, 0, 7, 0, 2, 4, 0, 0, 0, 0, 0];
        r.take(&from_dsp(DATA, PORT, 1, &good));
        assert_eq!(r.answer(7, 0x21), Some(0));
        assert_eq!(r.next_out().map(|p| p[4]), Some(RESUME as u8));
        let bad = [2, 8, 0, 0x21, 0, 7, 0, 2, 4, 0, 1, 0, 3, 0];
        r.take(&from_dsp(DATA, PORT, 0, &bad));
        assert_eq!(r.answer(8, 0x21), Some(0x1_0003));
        r.take(&from_dsp(DEL_SERVER, 0xffff_fffe, 0, &new));
        assert_eq!(r.find(0x301), None);
    }

    #[test]
    fn the_short_header_is_read_and_nonsense_is_not() {
        let mut short = alloc::vec![3, DATA as u8, 0, 1];
        short.extend_from_slice(&14u32.to_le_bytes());
        for v in [5u16, 9, 1, PORT as u16, 0, 0] {
            short.extend_from_slice(&v.to_le_bytes());
        }
        short.extend_from_slice(&[2, 7, 0, 0x21, 0, 7, 0, 2, 4, 0, 0, 0, 0, 0]);
        let mut r = Router::default();
        r.take(&short);
        assert_eq!(r.answer(7, 0x21), Some(0));
        for n in 0..short.len() {
            r.take(&short[..n]);
        }
        r.take(&from_dsp(
            DATA,
            PORT,
            0,
            &[2, 7, 0, 0x21, 0, 9, 0, 1, 0xff, 0xff],
        ));
        assert_eq!(r.answer(7, 0x21), Some(u32::MAX));
        let mut huge = from_dsp(DATA, PORT, 0, &[]);
        huge[20..24].fill(0xff);
        r.take(&huge);
        assert!(r.inbox.is_empty() && r.servers().is_empty());
    }
}
