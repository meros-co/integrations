//! DNS messages (RFC 1035 section 4) as mDNS (RFC 6762) and DNS-SD (RFC 6763)
//! use them: reading a response's PTR, SRV, TXT, A and AAAA records, and
//! writing a query.

use std::net::{Ipv4Addr, Ipv6Addr};

pub(crate) const TYPE_A: u16 = 1;
pub(crate) const TYPE_PTR: u16 = 12;
pub(crate) const TYPE_TXT: u16 = 16;
pub(crate) const TYPE_AAAA: u16 = 28;
pub(crate) const TYPE_SRV: u16 = 33;
pub(crate) const CLASS_IN: u16 = 1;
/// The top bit of a record's class is the cache-flush bit (RFC 6762 §10.2).
pub(crate) const CLASS_MASK: u16 = 0x7fff;
pub(crate) const MAX_NAME: usize = 255;

/// A domain name as its labels. Labels are bytes: an instance label may hold
/// any UTF-8, dots included (RFC 6763 §4.3).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Name(pub(crate) Vec<Vec<u8>>);

impl Name {
    /// A name with no dot inside a label, such as a service type.
    pub(crate) fn dotted(text: &str) -> Name {
        Name(
            text.split('.')
                .filter(|l| !l.is_empty())
                .map(|l| l.as_bytes().to_vec())
                .collect(),
        )
    }

    /// Dotted text, a '.' or '\' inside a label escaped with '\'.
    pub(crate) fn text(&self) -> String {
        let mut out = String::new();
        for (i, label) in self.0.iter().enumerate() {
            if i > 0 {
                out.push('.');
            }
            for c in String::from_utf8_lossy(label).chars() {
                if c == '.' || c == '\\' {
                    out.push('\\');
                }
                out.push(c);
            }
        }
        out
    }

    /// For comparing: names are equal without regard to ASCII case (§16).
    pub(crate) fn key(&self) -> String {
        self.text().to_ascii_lowercase()
    }

    pub(crate) fn parent(&self) -> Name {
        Name(self.0.iter().skip(1).cloned().collect())
    }

    /// The first label: an instance's own name.
    pub(crate) fn first(&self) -> String {
        self.0
            .first()
            .map(|l| String::from_utf8_lossy(l).into_owned())
            .unwrap_or_default()
    }

    /// Uncompressed wire form; `None` for a label over 63 bytes or a name
    /// over 255.
    pub(crate) fn encode(&self, out: &mut Vec<u8>) -> Option<()> {
        let length: usize = self.0.iter().map(|l| l.len() + 1).sum::<usize>() + 1;
        if length > MAX_NAME || self.0.iter().any(|l| l.is_empty() || l.len() > 63) {
            return None;
        }
        for label in &self.0 {
            out.push(label.len() as u8);
            out.extend_from_slice(label);
        }
        out.push(0);
        Some(())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Data {
    Ptr(Name),
    Srv { port: u16, target: Name },
    Txt(Vec<Vec<u8>>),
    A(Ipv4Addr),
    Aaaa(Ipv6Addr),
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Record {
    pub(crate) name: Name,
    pub(crate) ttl: u32,
    pub(crate) data: Data,
    /// The cache-flush bit (RFC 6762 §10.2): this record replaces what was
    /// heard before for its name and type.
    pub(crate) flush: bool,
}

#[derive(Debug, PartialEq)]
pub(crate) struct Message {
    pub(crate) response: bool,
    /// Answers, authority and additional records alike: mDNS answers often
    /// arrive as additional records (RFC 6763 §12).
    pub(crate) records: Vec<Record>,
}

pub(crate) fn u16_at(packet: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes([*packet.get(at)?, *packet.get(at + 1)?]))
}

pub(crate) fn u32_at(packet: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(packet.get(at..at + 4)?.try_into().ok()?))
}

/// The name at `start`, following compression pointers (RFC 1035 §4.1.4),
/// and where the record stream continues after it. A pointer must point
/// before every place this name has been read from, so a name cannot loop.
pub(crate) fn read_name(packet: &[u8], start: usize) -> Option<(Name, usize)> {
    let mut labels = Vec::new();
    let mut at = start;
    let mut lowest = start;
    let mut resume = None;
    let mut length = 1;
    loop {
        let len = *packet.get(at)? as usize;
        match len & 0xc0 {
            0x00 if len == 0 => return Some((Name(labels), resume.unwrap_or(at + 1))),
            0x00 => {
                length += len + 1;
                if length > MAX_NAME {
                    return None;
                }
                labels.push(packet.get(at + 1..at + 1 + len)?.to_vec());
                at += 1 + len;
            }
            0xc0 => {
                let target = ((len & 0x3f) << 8) | *packet.get(at + 1)? as usize;
                resume.get_or_insert(at + 2);
                if target >= lowest {
                    return None;
                }
                lowest = target;
                at = target;
            }
            // 0x40 and 0x80 are extended label types no responder sends.
            _ => return None,
        }
    }
}

/// A DNS message's records of the types discovery reads, or `None` for a
/// message that is malformed or carries an opcode or rcode other than 0
/// (RFC 6762 §18.3, §18.11).
pub(crate) fn parse(packet: &[u8]) -> Option<Message> {
    let flags = u16_at(packet, 2)?;
    let count = |at| u16_at(packet, at).map(usize::from);
    let (questions, answers, authority, additional) = (count(4)?, count(6)?, count(8)?, count(10)?);
    if (flags >> 11) & 0xf != 0 || flags & 0xf != 0 {
        return None;
    }
    let mut at = 12;
    for _ in 0..questions {
        let (_, next) = read_name(packet, at)?;
        at = next + 4;
        if at > packet.len() {
            return None;
        }
    }
    let mut records = Vec::new();
    for _ in 0..answers + authority + additional {
        let (name, next) = read_name(packet, at)?;
        let rtype = u16_at(packet, next)?;
        let raw_class = u16_at(packet, next + 2)?;
        let class = raw_class & CLASS_MASK;
        let flush = raw_class & !CLASS_MASK != 0;
        let ttl = u32_at(packet, next + 4)?;
        let start = next + 10;
        let end = start + usize::from(u16_at(packet, next + 8)?);
        let rdata = packet.get(start..end)?;
        at = end;
        if class != CLASS_IN {
            continue;
        }
        let data = match rtype {
            TYPE_A => Data::A(<[u8; 4]>::try_from(rdata).ok()?.into()),
            TYPE_AAAA => Data::Aaaa(<[u8; 16]>::try_from(rdata).ok()?.into()),
            TYPE_PTR => {
                let (target, after) = read_name(packet, start)?;
                if after != end {
                    return None;
                }
                Data::Ptr(target)
            }
            TYPE_SRV => {
                // priority, weight, port, target (RFC 2782).
                let port = u16_at(rdata, 4)?;
                let (target, after) = read_name(packet, start + 6)?;
                if after != end {
                    return None;
                }
                Data::Srv { port, target }
            }
            TYPE_TXT => {
                let mut strings = Vec::new();
                let mut i = 0;
                while i < rdata.len() {
                    let len = rdata[i] as usize;
                    strings.push(rdata.get(i + 1..i + 1 + len)?.to_vec());
                    i += 1 + len;
                }
                Data::Txt(strings)
            }
            _ => continue,
        };
        records.push(Record {
            name,
            ttl,
            data,
            flush,
        });
    }
    Some(Message {
        response: flags & 0x8000 != 0,
        records,
    })
}

/// A query (ID 0, RFC 6762 §18.1; QU clear, so answers are multicast, or
/// unicast to a query from another port) with as many of `questions` as fit
/// in `limit` bytes. Returns the message and how many questions it holds.
pub(crate) fn query(questions: &[(Name, u16)], limit: usize) -> (Vec<u8>, usize) {
    let mut out = vec![0u8; 12];
    let mut held = 0u16;
    for (name, qtype) in questions {
        let mut q = Vec::new();
        if name.encode(&mut q).is_none() {
            continue;
        }
        q.extend_from_slice(&qtype.to_be_bytes());
        q.extend_from_slice(&CLASS_IN.to_be_bytes());
        if out.len() + q.len() > limit {
            break;
        }
        out.extend_from_slice(&q);
        held += 1;
    }
    out[4..6].copy_from_slice(&held.to_be_bytes());
    (out, usize::from(held))
}

/// A TXT record's strings as keys and values (RFC 6763 §6): keys without
/// regard to case, the first of a repeated key kept, a string without '='
/// a key with no value, an empty key dropped.
pub(crate) fn txt_pairs(strings: &[Vec<u8>]) -> Vec<(String, Option<String>)> {
    let mut pairs: Vec<(String, Option<String>)> = Vec::new();
    for s in strings {
        let (key, value) = match s.iter().position(|&b| b == b'=') {
            Some(i) => (&s[..i], Some(&s[i + 1..])),
            None => (&s[..], None),
        };
        let key = String::from_utf8_lossy(key).into_owned();
        if key.is_empty() || pairs.iter().any(|(k, _)| k.eq_ignore_ascii_case(&key)) {
            continue;
        }
        pairs.push((key, value.map(|v| String::from_utf8_lossy(v).into_owned())));
    }
    pairs
}

pub(crate) fn txt_get<'a>(pairs: &'a [(String, Option<String>)], key: &str) -> Option<&'a str> {
    pairs
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .and_then(|(_, v)| v.as_deref())
}
