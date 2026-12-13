//! Local DNS policy: one IN A/AAAA question, optionally with EDNS(0).
//! Wire format: RFC 1035 §§4.1–4.2; EDNS: RFC 6891 §§6–7.
use std::{collections::BTreeSet, net::Ipv4Addr};

const HEADER_LEN: usize = 12;
const MAX_NAME: usize = 255;
const QUESTION_TAIL: usize = 4;
const A_RECORD_LEN: usize = 16;
const OPT_LEN: usize = 11;
const UDP_PAYLOAD: u16 = 1232;
pub(super) const MAX_RESPONSE: usize =
    HEADER_LEN + MAX_NAME + QUESTION_TAIL + A_RECORD_LEN + OPT_LEN;

const FORMERR: u8 = 1;
const NOTIMP: u8 = 4;
const REFUSED: u8 = 5;
const BADVERS: u8 = 16;

pub(super) type Domains = BTreeSet<Vec<u8>>;

pub(in crate::provisioning) fn encode_domain(domain: &str) -> Option<Vec<u8>> {
    if domain.len() > MAX_NAME - 2 {
        return None;
    }
    let mut wire = Vec::with_capacity(domain.len() + 2);
    for label in domain.split('.') {
        if label.is_empty()
            || label.len() > 63
            || label.starts_with('-')
            || label.ends_with('-')
            || !label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return None;
        }
        wire.push(label.len() as u8);
        wire.extend(label.bytes().map(|b| b.to_ascii_lowercase()));
    }
    wire.push(0);
    Some(wire)
}

fn question_name_len(body: &[u8]) -> Option<usize> {
    // The first question has no earlier name to reference; no compression
    // pointers or extended label types are accepted here.
    let mut end = 0;
    loop {
        let label_len = usize::from(*body.get(end)?);
        end += 1;
        if label_len == 0 {
            return Some(end);
        }
        end += label_len;
        if label_len > 63 || end >= MAX_NAME {
            return None;
        }
    }
}

fn opt_version(opt: &[u8]) -> Option<u8> {
    let rdlen = u16::from_be_bytes(opt.get(9..11)?.try_into().ok()?);
    let mut options = opt.get(OPT_LEN..)?;
    if options.len() != usize::from(rdlen) {
        return None;
    }
    // No EDNS options are implemented. Skip well-formed TLVs without echoing
    // them (e.g. DNS cookies, client subnet, or padding).
    while !options.is_empty() {
        let len = u16::from_be_bytes(options.get(2..4)?.try_into().ok()?);
        options = options.get(4 + usize::from(len)..)?;
    }
    Some(opt[6])
}

pub(super) fn response(query: &[u8], domains: &Domains, address: Ipv4Addr) -> Option<Vec<u8>> {
    let header = query.get(..HEADER_LEN)?;
    if header[2] & 0x80 != 0 {
        return None; // Never answer another response.
    }
    let opcode = header[2] & 0x78;
    let build = |question: &[u8], rcode: u8, answer: bool, edns: Option<u8>| {
        let mut reply = Vec::with_capacity(
            HEADER_LEN
                + question.len()
                + usize::from(answer) * A_RECORD_LEN
                + usize::from(edns.is_some()) * OPT_LEN,
        );
        reply.extend_from_slice(&header[..2]);
        // Echo ID, opcode and RD; this local policy is neither authoritative
        // nor recursive and does not assert DNSSEC validation (AA/RA/AD = 0).
        reply.extend_from_slice(&[0x80 | opcode | (header[2] & 1), rcode & 0x0f]);
        reply.extend_from_slice(&[
            0,
            u8::from(!question.is_empty()),
            0,
            u8::from(answer),
            0,
            0,
            0,
            u8::from(edns.is_some()),
        ]);
        reply.extend_from_slice(question);
        if answer {
            // Compression pointer to the echoed question; TTL 0 avoids
            // retaining an old management address after migration.
            reply.extend_from_slice(&[0xc0, 0x0c, 0, 1, 0, 1, 0, 0, 0, 0, 0, 4]);
            reply.extend_from_slice(&address.octets());
        }
        if let Some(dnssec_ok) = edns {
            reply.extend_from_slice(&[0, 0, 41]); // root owner, OPT type
            reply.extend_from_slice(&UDP_PAYLOAD.to_be_bytes());
            reply.extend_from_slice(&[rcode >> 4, 0, dnssec_ok, 0, 0, 0]); // version 0, no options
        }
        reply
    };
    if opcode != 0 {
        return Some(build(&[], NOTIMP, false, None));
    }
    let body = &query[HEADER_LEN..];
    let Some((name_len, question)) = question_name_len(body)
        .and_then(|len| {
            body.get(..len + QUESTION_TAIL)
                .map(|question| (len, question))
        })
        .filter(|_| header[4..6] == [0, 1])
    else {
        return Some(build(&[], FORMERR, false, None));
    };
    let extra = &body[question.len()..];
    let edns = (header[10..12] != [0, 0] && extra.starts_with(&[0, 0, 41]))
        .then(|| extra.get(7).copied().unwrap_or(0) & 0x80); // Echo DO per RFC 3225.
    let version = match header[6..12] {
        [0, 0, 0, 0, 0, 0] if extra.is_empty() => 0,
        [0, 0, 0, 0, 0, 1] if edns.is_some() => match opt_version(extra) {
            Some(version) => version,
            None => return Some(build(question, FORMERR, false, edns)),
        },
        _ => return Some(build(question, FORMERR, false, edns)),
    };
    if version != 0 {
        return Some(build(question, BADVERS, false, edns));
    }
    let mut name = [0; MAX_NAME];
    name[..name_len].copy_from_slice(&question[..name_len]);
    name[..name_len].make_ascii_lowercase();
    let answer = if domains.contains(&name[..name_len]) {
        match question[name_len..] {
            [0, 1, 0, 1] => Some(true),   // A, IN
            [0, 28, 0, 1] => Some(false), // AAAA, IN: NOERROR without a record
            _ => None,
        }
    } else {
        None
    };
    Some(build(
        question,
        if answer.is_some() { 0 } else { REFUSED },
        answer == Some(true),
        edns,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    // ID 0x1234, RD, one IN A question for rMs.ExAmPlE.INVALID.
    const QUERY: &[u8] =
        b"\x12\x34\x01\x00\0\x01\0\0\0\0\0\0\x03rMs\x07ExAmPlE\x07INVALID\0\0\x01\0\x01";
    const IP: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 1);

    fn answer(query: &[u8]) -> Vec<u8> {
        response(
            query,
            &BTreeSet::from([encode_domain("rms.example.invalid").unwrap()]),
            IP,
        )
        .unwrap()
    }

    #[test]
    fn exact_a_aaaa_and_refusal() {
        let reply = answer(QUERY);
        assert_eq!(&reply[..12], b"\x12\x34\x81\x00\0\x01\0\x01\0\0\0\0");
        assert_eq!(&reply[12..QUERY.len()], &QUERY[12..]);
        assert_eq!(
            &reply[QUERY.len()..],
            b"\xc0\x0c\0\x01\0\x01\0\0\0\0\0\x04\xc0\0\x02\x01"
        );

        let mut aaaa = QUERY.to_vec();
        aaaa[QUERY.len() - 3] = 28;
        let reply = answer(&aaaa);
        assert_eq!(&reply[2..12], b"\x81\0\0\x01\0\0\0\0\0\0");
        assert_eq!(&reply[12..], &aaaa[12..]);

        let mut other = QUERY.to_vec();
        other[17] = b'X';
        let mut any = QUERY.to_vec();
        any[QUERY.len() - 3] = 255;
        let mut other_class = QUERY.to_vec();
        other_class[QUERY.len() - 1] = 3;
        for query in [other, any, other_class] {
            assert_eq!(&answer(&query)[2..12], b"\x81\x05\0\x01\0\0\0\0\0\0");
        }
    }

    #[test]
    fn edns_ignores_valid_options_and_signals_bad_versions_and_formats() {
        let mut query = QUERY.to_vec();
        query[11] = 1;
        query.extend_from_slice(b"\0\0\x29\x10\0\0\0\x80\0\0\x07\0\x0c\0\x03\0\0\0");
        let opt = QUERY.len();
        let reply = answer(&query);
        assert_eq!(&reply[6..12], b"\0\x01\0\0\0\x01");
        assert_eq!(
            &reply[reply.len() - OPT_LEN..],
            b"\0\0\x29\x04\xd0\0\0\x80\0\0\0"
        );

        query[opt + 6] = 1;
        let reply = answer(&query);
        assert_eq!(reply[3], 0);
        assert_eq!(&reply[6..12], b"\0\0\0\0\0\x01");
        assert_eq!(&reply[opt + 5..opt + 7], &[1, 0]);

        query[opt + 6] = 0;
        query[opt + OPT_LEN + 3] = 255;
        let reply = answer(&query);
        assert_eq!(reply[3], FORMERR);
        assert_eq!(reply[11], 1);
        query[11] = 2;
        query.extend_from_slice(b"\0\0\x29\x10\0\0\0\0\0\0\0");
        let reply = answer(&query);
        assert_eq!(reply[3], FORMERR);
        assert_eq!(reply[11], 1);
    }

    #[test]
    fn malformed_messages_do_not_answer_with_records() {
        for end in 0..QUERY.len() {
            let reply = response(&QUERY[..end], &BTreeSet::new(), IP);
            if end < HEADER_LEN {
                assert!(reply.is_none());
            } else {
                assert_eq!(&reply.unwrap()[3..], b"\x01\0\0\0\0\0\0\0\0");
            }
        }
        let mut query = QUERY.to_vec();
        query[12..14].copy_from_slice(&[0xc0, 0x0c]);
        assert_eq!(answer(&query)[3], FORMERR);
        query = QUERY.to_vec();
        query.push(0);
        assert_eq!(answer(&query)[3], FORMERR);
        query[2] = 0x29; // UPDATE, RD
        assert_eq!(&answer(&query)[2..4], &[0xa9, NOTIMP]);
        query[2] |= 0x80;
        assert!(response(&query, &BTreeSet::new(), IP).is_none());
    }

    #[test]
    fn maximal_response_fits_legacy_udp_limit() {
        let label = "x".repeat(63);
        let name = encode_domain(&format!("{label}.{label}.{label}.{}", &label[..61])).unwrap();
        assert_eq!(name.len(), MAX_NAME);
        let mut query = QUERY[..12].to_vec();
        query[11] = 1;
        query.extend_from_slice(&name);
        query.extend_from_slice(b"\0\x01\0\x01\0\0\x29\x02\0\0\0\0\0\0\0");
        let reply = response(&query, &BTreeSet::from([name]), IP).unwrap();
        assert_eq!(reply.len(), MAX_RESPONSE);
        assert!(reply.len() <= 512);
    }
}
