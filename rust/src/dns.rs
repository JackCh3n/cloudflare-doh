//! DNS wire-format helpers used by the DoH proxy.
//!
//! The parsing and cache-validation rules mirror `server/main.go`. In
//! particular, cache keys exclude the transaction ID but distinguish queries
//! with and without EDNS, and pseudo resource records never contribute a TTL.

use base64::{
    engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD},
    Engine as _,
};

const DNS_HEADER_LEN: usize = 12;
const TYPE_OPT: u16 = 41;
const TYPE_TKEY: u16 = 249;
const TYPE_TSIG: u16 = 250;

/// The parts of a DNS query needed for cache lookup and response validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DnsQuery {
    /// Transaction ID from the query header.
    pub id: u16,
    /// Raw QNAME + QTYPE + QCLASS bytes, without the DNS header.
    pub question: Vec<u8>,
    /// Cache key: flags + question + a one-byte EDNS marker.
    ///
    /// The EDNS marker uses bit 0 for the presence of OPT and bit 1 for DO.
    pub key: Vec<u8>,
}

#[derive(Clone, Copy)]
struct ResourceRecord {
    ttl_offset: usize,
    typ: u16,
    next: usize,
}

fn be_u16(body: &[u8], offset: usize) -> Option<u16> {
    let bytes = body.get(offset..offset.checked_add(2)?)?;
    Some(u16::from_be_bytes([bytes[0], bytes[1]]))
}

fn be_u32(body: &[u8], offset: usize) -> Option<u32> {
    let bytes = body.get(offset..offset.checked_add(4)?)?;
    Some(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

/// Parse one resource record starting at `offset`.
///
/// Compression pointers are skipped rather than followed, matching the Go
/// implementation: the records only need to be structurally walkable.
fn rr_next(body: &[u8], mut offset: usize) -> Option<ResourceRecord> {
    if offset >= body.len() {
        return None;
    }

    if body[offset] & 0xc0 == 0xc0 {
        offset = offset.checked_add(2)?;
    } else {
        loop {
            let label_len = *body.get(offset)?;
            if label_len == 0 {
                offset = offset.checked_add(1)?;
                break;
            }
            if label_len & 0xc0 != 0 {
                return None;
            }
            offset = offset.checked_add(1 + usize::from(label_len))?;
        }
    }

    let fixed_end = offset.checked_add(10)?;
    if fixed_end > body.len() {
        return None;
    }

    let typ = be_u16(body, offset)?;
    let rdlen = usize::from(be_u16(body, offset.checked_add(8)?)?);
    let next = fixed_end.checked_add(rdlen)?;
    if next > body.len() {
        return None;
    }

    Some(ResourceRecord {
        ttl_offset: offset.checked_add(4)?,
        typ,
        next,
    })
}

/// Return the first record offset and the total ANCOUNT + NSCOUNT + ARCOUNT.
fn dns_section_start(body: &[u8]) -> Option<(usize, usize)> {
    if body.len() < DNS_HEADER_LEN {
        return None;
    }

    let qdcount = usize::from(be_u16(body, 4)?);
    let mut offset = DNS_HEADER_LEN;
    for _ in 0..qdcount {
        loop {
            let label_len = *body.get(offset)?;
            if label_len == 0 {
                offset = offset.checked_add(1)?;
                break;
            }
            if label_len & 0xc0 != 0 {
                // Response questions occasionally contain a compression
                // pointer. The Go helper skips it as a two-byte name.
                offset = offset.checked_add(2)?;
                break;
            }
            offset = offset.checked_add(1 + usize::from(label_len))?;
        }
        offset = offset.checked_add(4)?; // QTYPE + QCLASS
        if offset > body.len() {
            return None;
        }
    }

    let ancount = usize::from(be_u16(body, 6)?);
    let nscount = usize::from(be_u16(body, 8)?);
    let arcount = usize::from(be_u16(body, 10)?);
    Some((offset, ancount + nscount + arcount))
}

fn is_pseudo_rr(typ: u16) -> bool {
    matches!(typ, TYPE_OPT | TYPE_TKEY | TYPE_TSIG)
}

/// `Ok(None)` means the message was valid but contained no non-pseudo RRs.
fn min_ttl_u32(body: &[u8]) -> Result<Option<u32>, ()> {
    let (mut offset, count) = dns_section_start(body).ok_or(())?;
    let mut minimum: Option<u32> = None;

    for _ in 0..count {
        let rr = rr_next(body, offset).ok_or(())?;
        if !is_pseudo_rr(rr.typ) {
            let ttl = be_u32(body, rr.ttl_offset).ok_or(())?;
            minimum = Some(minimum.map_or(ttl, |current| current.min(ttl)));
        }
        offset = rr.next;
    }

    Ok(minimum)
}

fn decrement_ttls_in_place(body: &mut [u8], sec: u32) -> bool {
    let (mut offset, count) = match dns_section_start(body) {
        Some(section) => section,
        None => return false,
    };

    for _ in 0..count {
        let rr = match rr_next(body, offset) {
            Some(rr) => rr,
            None => return false,
        };

        if !is_pseudo_rr(rr.typ) {
            let ttl = match be_u32(body, rr.ttl_offset) {
                Some(ttl) => ttl,
                None => return false,
            };
            let Some(ttl_end) = rr.ttl_offset.checked_add(4) else {
                return false;
            };
            let Some(slot) = body.get_mut(rr.ttl_offset..ttl_end) else {
                return false;
            };
            slot.copy_from_slice(&ttl.saturating_sub(sec).to_be_bytes());
        }

        offset = rr.next;
    }

    true
}

fn rewrite_id_in_place(body: &mut [u8], id: u16) {
    if body.len() >= 2 {
        body[0] = (id >> 8) as u8;
        body[1] = id as u8;
    }
}

/// Parse a DNS query and construct its transaction-ID-independent cache key.
pub fn parse_query(body: &[u8]) -> Option<DnsQuery> {
    if body.len() < 17 || be_u16(body, 4)? != 1 {
        return None;
    }

    let mut offset = DNS_HEADER_LEN;
    loop {
        let label_len = *body.get(offset)?;
        if label_len == 0 {
            offset = offset.checked_add(1)?;
            break;
        }
        // Compression pointers are not valid in a question name.
        if label_len & 0xc0 != 0 {
            return None;
        }
        offset = offset.checked_add(1 + usize::from(label_len))?;
    }

    let question_end = offset.checked_add(4)?;
    if question_end > body.len() {
        return None;
    }
    let question = body[DNS_HEADER_LEN..question_end].to_vec();

    let ancount = usize::from(be_u16(body, 6)?);
    let nscount = usize::from(be_u16(body, 8)?);
    let arcount = usize::from(be_u16(body, 10)?);
    let record_count = ancount + nscount + arcount;
    let answer_and_authority = ancount + nscount;

    let mut has_opt = false;
    let mut do_bit = false;
    let mut record_offset = question_end;
    for record_index in 0..record_count {
        let rr = rr_next(body, record_offset)?;
        if record_index >= answer_and_authority && rr.typ == TYPE_OPT {
            has_opt = true;
            // OPT reuses the TTL field for extended RCODE/flags. DO is its
            // most significant bit; the remaining bits do not enter the key.
            do_bit = body.get(rr.ttl_offset).is_some_and(|byte| byte & 0x80 != 0);
        }
        record_offset = rr.next;
    }

    let mut key = Vec::with_capacity(2 + question.len() + 1);
    key.extend_from_slice(&body[2..4]);
    key.extend_from_slice(&question);
    key.push(u8::from(has_opt) | (u8::from(do_bit) << 1));

    Some(DnsQuery {
        id: be_u16(body, 0)?,
        question,
        key,
    })
}

fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Percent-decode one query component. `+` is deliberately preserved: a raw
/// standard-base64 value may legitimately contain it, while `%2B` also works.
fn percent_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut offset = 0;

    while offset < bytes.len() {
        if bytes[offset] == b'%' {
            let end = offset.checked_add(2)?;
            if end >= bytes.len() {
                return None;
            }
            let high = hex_digit(bytes[offset + 1])?;
            let low = hex_digit(bytes[offset + 2])?;
            decoded.push((high << 4) | low);
            offset = end.checked_add(1)?;
        } else {
            decoded.push(bytes[offset]);
            offset += 1;
        }
    }

    String::from_utf8(decoded).ok()
}

fn decode_base64(value: &str) -> Option<Vec<u8>> {
    URL_SAFE_NO_PAD
        .decode(value)
        .or_else(|_| URL_SAFE.decode(value))
        .or_else(|_| STANDARD_NO_PAD.decode(value))
        .or_else(|_| STANDARD.decode(value))
        .ok()
}

/// Extract and decode the `dns` parameter from a raw URL query string.
///
/// Accepts padded/unpadded base64url and padded/unpadded standard base64.
/// Percent-encoded values are decoded before base64 processing.
pub fn decode_get_body(raw_query: &str) -> Option<Vec<u8>> {
    let raw_query = raw_query.strip_prefix('?').unwrap_or(raw_query);

    for field in raw_query.split('&') {
        if field.is_empty() {
            continue;
        }
        let (name, value) = field.split_once('=').unwrap_or((field, ""));
        let name = match percent_decode(name) {
            Some(name) => name,
            None => continue,
        };
        if name != "dns" {
            continue;
        }
        if value.is_empty() {
            return None;
        }
        let value = percent_decode(value)?;
        return decode_base64(&value);
    }

    None
}

/// Return the minimum non-pseudo resource-record TTL, or `-1` when malformed
/// or when no real record exists. Values above `i32::MAX` saturate.
#[allow(dead_code)]
pub fn dns_min_ttl(body: &[u8]) -> i32 {
    match min_ttl_u32(body) {
        Ok(Some(ttl)) => ttl.min(i32::MAX as u32) as i32,
        _ => -1,
    }
}

/// Return a copy with every non-pseudo RR TTL reduced by `sec`, saturating at
/// zero. Malformed messages are returned unchanged.
#[allow(dead_code)]
pub fn decrement_ttls(body: &[u8], sec: u32) -> Vec<u8> {
    let mut output = body.to_vec();
    if decrement_ttls_in_place(&mut output, sec) {
        output
    } else {
        body.to_vec()
    }
}

/// Rewrite a cached response's transaction ID and decrement its TTLs in one
/// copy. If the DNS structure is malformed, only the ID is rewritten.
pub fn rewrite_cached_response(body: &[u8], sec: u32, id: u16) -> Vec<u8> {
    let mut output = body.to_vec();
    rewrite_id_in_place(&mut output, id);

    if !decrement_ttls_in_place(&mut output, sec) {
        output = body.to_vec();
        rewrite_id_in_place(&mut output, id);
    }

    output
}

fn is_token_char(byte: u8) -> bool {
    byte > 0x20
        && byte < 0x7f
        && !matches!(
            byte,
            b'(' | b')'
                | b'<'
                | b'>'
                | b'@'
                | b','
                | b';'
                | b':'
                | b'\\'
                | b'"'
                | b'/'
                | b'['
                | b']'
                | b'?'
                | b'='
        )
}

fn consume_token(input: &str) -> Option<(&str, &str)> {
    let len = input
        .as_bytes()
        .iter()
        .take_while(|&&byte| is_token_char(byte))
        .count();
    if len == 0 {
        None
    } else {
        Some(input.split_at(len))
    }
}

fn consume_mime_value(input: &str) -> Option<(&str, &str)> {
    let Some(quoted) = input.strip_prefix('"') else {
        return consume_token(input);
    };

    let bytes = quoted.as_bytes();
    let mut offset = 0;
    while offset < bytes.len() {
        match bytes[offset] {
            b'"' => return Some((&quoted[..offset], &quoted[offset + 1..])),
            b'\\' => {
                offset = offset.checked_add(1)?;
                if offset >= bytes.len() || matches!(bytes[offset], b'\r' | b'\n') {
                    return None;
                }
            }
            b'\r' | b'\n' => return None,
            _ => {}
        }
        offset += 1;
    }

    None
}

fn trim_ows(input: &str) -> &str {
    input.trim_matches(char::is_whitespace)
}

/// Validate the media type and optional parameters sufficiently to mirror
/// `mime.ParseMediaType` for the Content-Type values accepted by the cache.
fn is_dns_message_content_type(value: &str) -> bool {
    let value = value.trim();
    let (base, parameters) = match value.split_once(';') {
        Some((base, parameters)) => (base.trim(), Some(parameters)),
        None => (value, None),
    };
    if !base.eq_ignore_ascii_case("application/dns-message") {
        return false;
    }

    let Some(mut rest) = parameters else {
        return true;
    };
    let mut first_parameter = true;

    loop {
        rest = trim_ows(rest);
        if rest.is_empty() {
            return true;
        }

        if !first_parameter {
            let Some(after_semicolon) = rest.strip_prefix(';') else {
                return false;
            };
            rest = trim_ows(after_semicolon);
            if rest.is_empty() {
                return true; // Go accepts a trailing semicolon.
            }
        }
        first_parameter = false;

        let Some((_, after_name)) = consume_token(rest) else {
            return false;
        };
        rest = trim_ows(after_name);
        let Some(after_equals) = rest.strip_prefix('=') else {
            return false;
        };
        rest = trim_ows(after_equals);
        let Some((_, after_value)) = consume_mime_value(rest) else {
            return false;
        };
        rest = after_value;
    }
}

/// Apply the cache-admission checks from `storeCache` and return the clamped
/// cache TTL. The response must belong to `query` and have a positive TTL.
pub fn cacheable_ttl(
    query: &DnsQuery,
    body: &[u8],
    content_type: &str,
    max_ttl: u32,
) -> Option<u32> {
    if max_ttl == 0 || !is_dns_message_content_type(content_type) {
        return None;
    }

    let question_end = DNS_HEADER_LEN.checked_add(query.question.len())?;
    if body.len() < question_end {
        return None;
    }
    if body[2] & 0x80 == 0 || body[2] & 0x02 != 0 {
        return None; // Not a response, or truncated.
    }
    if be_u16(body, 4)? != 1 || !body[DNS_HEADER_LEN..question_end].eq(query.question.as_slice()) {
        return None;
    }
    if be_u16(body, 0)? != query.id {
        return None;
    }

    let rcode = body[3] & 0x0f;
    if rcode != 0 && rcode != 3 {
        return None;
    }

    let ttl = match min_ttl_u32(body) {
        Ok(Some(ttl)) if ttl > 0 => ttl,
        _ => return None,
    };
    Some(ttl.min(max_ttl))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_query(id: u16) -> Vec<u8> {
        let mut query = vec![
            (id >> 8) as u8,
            id as u8,
            0x01,
            0x00,
            0,
            1,
            0,
            0,
            0,
            0,
            0,
            0,
        ];
        query.extend_from_slice(&[2, b'q', b'q', 3, b'c', b'o', b'm', 0, 0, 1, 0, 1]);
        query
    }

    fn question_len(query: &[u8]) -> usize {
        let mut offset = DNS_HEADER_LEN;
        while query[offset] != 0 {
            offset += 1 + usize::from(query[offset]);
        }
        offset + 1 - DNS_HEADER_LEN + 4
    }

    fn push_rr(
        body: &mut Vec<u8>,
        count_offset: usize,
        name: &[u8],
        typ: u16,
        class: u16,
        ttl: u32,
        rdata: &[u8],
    ) {
        body.extend_from_slice(name);
        body.extend_from_slice(&typ.to_be_bytes());
        body.extend_from_slice(&class.to_be_bytes());
        body.extend_from_slice(&ttl.to_be_bytes());
        body.extend_from_slice(&(rdata.len() as u16).to_be_bytes());
        body.extend_from_slice(rdata);

        let count = be_u16(body, count_offset).unwrap();
        body[count_offset..count_offset + 2].copy_from_slice(&(count + 1).to_be_bytes());
    }

    fn with_opt(query: &[u8], do_bit: bool) -> Vec<u8> {
        let mut output = query.to_vec();
        let ttl = if do_bit { 0x8000_0000 } else { 0 };
        push_rr(&mut output, 10, &[0], TYPE_OPT, 1232, ttl, &[]);
        output
    }

    fn build_response(query: &[u8], ttl: u32) -> Vec<u8> {
        let qlen = question_len(query);
        let mut response = vec![query[0], query[1], 0x81, 0x80, 0, 1, 0, 1, 0, 0, 0, 0];
        response.extend_from_slice(&query[DNS_HEADER_LEN..DNS_HEADER_LEN + qlen]);
        response.extend_from_slice(&[0xc0, 0x0c, 0, 1, 0, 1]);
        response.extend_from_slice(&ttl.to_be_bytes());
        response.extend_from_slice(&[0, 4, 1, 2, 3, 4]);
        response
    }

    #[test]
    fn parse_query_builds_id_independent_key() {
        let query = parse_query(&make_query(0xbeef)).unwrap();
        assert_eq!(query.id, 0xbeef);
        assert_eq!(query.question.as_slice(), &make_query(0)[12..]);
        assert_eq!(&query.key[..2], &[0x01, 0x00]);
        assert_eq!(
            &query.key[2..2 + query.question.len()],
            query.question.as_slice()
        );
        assert_eq!(query.key.last(), Some(&0));

        let other = parse_query(&make_query(0x1234)).unwrap();
        assert_eq!(query.key, other.key);

        let mut changed_flags = make_query(0xbeef);
        changed_flags[2] ^= 0x01;
        assert_ne!(query.key, parse_query(&changed_flags).unwrap().key);

        let mut changed_question = make_query(0xbeef);
        changed_question[13] = b'w';
        assert_ne!(query.key, parse_query(&changed_question).unwrap().key);
    }

    #[test]
    fn parse_query_distinguishes_edns_and_do_bit() {
        let plain = parse_query(&make_query(1)).unwrap();
        let edns = parse_query(&with_opt(&make_query(2), false)).unwrap();
        let dnssec = parse_query(&with_opt(&make_query(3), true)).unwrap();

        assert_eq!(plain.key.last(), Some(&0));
        assert_eq!(edns.key.last(), Some(&1));
        assert_eq!(dnssec.key.last(), Some(&3));
        assert_ne!(plain.key, edns.key);
        assert_ne!(edns.key, dnssec.key);
        assert_ne!(plain.key, dnssec.key);

        // Extended RCODE/flags, UDP payload size, and OPT RDATA do not enter
        // the key; only OPT presence and the DO bit do.
        let mut other = with_opt(&make_query(4), false);
        let opt_start = other.len() - 11;
        other[opt_start + 3..opt_start + 5].copy_from_slice(&4096u16.to_be_bytes());
        other[opt_start + 5] = 0x40;
        other[opt_start + 6] = 0x12;
        other[opt_start + 7] = 0x34;
        assert_eq!(edns.key, parse_query(&other).unwrap().key);
    }

    #[test]
    fn parse_query_rejects_malformed_questions_and_records() {
        assert!(parse_query(&[]).is_none());
        assert!(parse_query(&[1, 2, 3]).is_none());

        let mut no_question = make_query(1);
        no_question[5] = 0;
        assert!(parse_query(&no_question).is_none());

        let mut pointer = make_query(1);
        pointer[12] = 0xc0;
        pointer[13] = 0x0c;
        assert!(parse_query(&pointer).is_none());

        let mut bad_label = make_query(1);
        bad_label[12] = 0x40;
        assert!(parse_query(&bad_label).is_none());

        let truncated = make_query(1);
        assert!(parse_query(&truncated[..truncated.len() - 1]).is_none());

        let mut missing_opt = with_opt(&make_query(1), false);
        missing_opt.pop();
        assert!(parse_query(&missing_opt).is_none());

        let mut bad_rdlen = with_opt(&make_query(1), false);
        let len = bad_rdlen.len();
        bad_rdlen[len - 2..].copy_from_slice(&1u16.to_be_bytes());
        assert!(parse_query(&bad_rdlen).is_none());
    }

    #[test]
    fn decode_get_body_accepts_all_base64_variants() {
        let raw = vec![0xfb, 0xef, 0xff, 0x00];
        let encodings = [
            URL_SAFE_NO_PAD.encode(&raw),
            URL_SAFE.encode(&raw),
            STANDARD_NO_PAD.encode(&raw),
            STANDARD.encode(&raw),
        ];

        for encoded in encodings {
            assert_eq!(
                decode_get_body(&format!("dns={encoded}")),
                Some(raw.clone()),
                "failed to decode {encoded}"
            );
        }

        assert_eq!(
            decode_get_body(&format!("?dns={}", URL_SAFE_NO_PAD.encode(&raw))),
            Some(raw.clone())
        );
        assert_eq!(
            decode_get_body(&format!("foo=bar&dns={}&x=y", URL_SAFE.encode(&raw))),
            Some(raw.clone())
        );
    }

    #[test]
    fn decode_get_body_handles_standard_base64_and_percent_encoding() {
        let raw = vec![0xfb, 0xef, 0xff, 0x00];
        let standard = STANDARD.encode(&raw);
        assert!(standard.contains("+//"));

        // A literal '+' is valid standard base64 and must not be treated as
        // a form-encoded space.
        assert_eq!(
            decode_get_body(&format!("dns={standard}")),
            Some(raw.clone())
        );
        assert_eq!(
            decode_get_body("dns=%2B%2B%2F%2FAA%3D%3D"),
            Some(raw.clone())
        );
        assert_eq!(decode_get_body("dns=AA"), Some(vec![0]));
    }

    #[test]
    fn decode_get_body_rejects_missing_or_invalid_parameters() {
        assert_eq!(decode_get_body(""), None);
        assert_eq!(decode_get_body("foo=bar"), None);
        assert_eq!(decode_get_body("dns="), None);
        assert_eq!(decode_get_body("dns=***"), None);
        assert_eq!(decode_get_body("dns=%ZZ"), None);
        assert_eq!(decode_get_body("dns=A"), None);
        assert_eq!(
            decode_get_body("dns=AA&dns=AQ"),
            Some(vec![0]),
            "the first dns parameter wins"
        );
    }

    #[test]
    fn dns_min_ttl_walks_all_sections_and_skips_pseudo_records() {
        let query = make_query(0x3344);
        let mut response = build_response(&query, 300);
        push_rr(&mut response, 8, &[0xc0, 0x0c], 6, 1, 100, &[0; 22]);
        push_rr(&mut response, 10, &[0], TYPE_OPT, 1232, 0x8000_0000, &[]);
        push_rr(&mut response, 10, &[0], TYPE_TKEY, 1, 1, &[]);
        push_rr(&mut response, 10, &[0], TYPE_TSIG, 1, 1, &[]);

        assert_eq!(dns_min_ttl(&response), 100);
        assert_eq!(dns_min_ttl(&build_response(&query, 0)), 0);
        assert_eq!(dns_min_ttl(&build_response(&query, u32::MAX)), i32::MAX);
    }

    #[test]
    fn dns_min_ttl_rejects_malformed_messages() {
        assert_eq!(dns_min_ttl(&[]), -1);
        assert_eq!(dns_min_ttl(&[0x33, 0x44, 0x81]), -1);

        let response = build_response(&make_query(1), 300);
        for cut in 0..response.len() {
            assert_eq!(dns_min_ttl(&response[..cut]), -1, "cut at {cut}");
        }

        let mut bad_name = response.clone();
        bad_name[12 + question_len(&make_query(1))] = 0x40;
        assert_eq!(dns_min_ttl(&bad_name), -1);
    }

    #[test]
    fn decrement_ttls_saturates_without_mutating_input_or_pseudo_ttls() {
        let query = make_query(0x3344);
        let base = build_response(&query, 300);
        let mut response = base.clone();
        push_rr(&mut response, 10, &[0], TYPE_OPT, 1232, 0x8000_0000, &[]);
        let opt_start = base.len();

        let output = decrement_ttls(&response, 100);
        assert_eq!(dns_min_ttl(&output), 200);
        assert_eq!(dns_min_ttl(&response), 300);
        assert_eq!(&output[opt_start + 5..opt_start + 9], &[0x80, 0, 0, 0]);
        assert_eq!(dns_min_ttl(&decrement_ttls(&response, u32::MAX)), 0);

        let mut malformed = response;
        malformed.pop();
        assert_eq!(decrement_ttls(&malformed, 100), malformed);
    }

    #[test]
    fn rewrite_cached_response_changes_id_and_ttl_together() {
        let response = build_response(&make_query(0x3344), 300);
        let output = rewrite_cached_response(&response, 100, 0xbeef);

        assert_eq!(&output[..2], &[0xbe, 0xef]);
        assert_eq!(dns_min_ttl(&output), 200);
        assert_eq!(&response[..2], &[0x33, 0x44]);
        assert_eq!(dns_min_ttl(&response), 300);
    }

    #[test]
    fn rewrite_cached_response_falls_back_safely_on_malformed_input() {
        let mut response = build_response(&make_query(0x3344), 300);
        response.pop();
        let output = rewrite_cached_response(&response, 100, 0xbeef);

        assert_eq!(&output[..2], &[0xbe, 0xef]);
        assert_eq!(&output[2..], &response[2..]);
        assert_eq!(rewrite_cached_response(&[], 1, 2), Vec::<u8>::new());
        assert_eq!(rewrite_cached_response(&[0x33], 1, 2), vec![0x33]);
    }

    #[test]
    fn cacheable_ttl_accepts_valid_responses_and_caps_ttl() {
        let raw_query = make_query(0x1234);
        let query = parse_query(&raw_query).unwrap();
        let response = build_response(&raw_query, 300);

        assert_eq!(
            cacheable_ttl(&query, &response, "application/dns-message", 300),
            Some(300)
        );
        assert_eq!(
            cacheable_ttl(
                &query,
                &response,
                "Application/DNS-Message; charset=utf-8",
                100
            ),
            Some(100)
        );
        assert_eq!(
            cacheable_ttl(
                &query,
                &response,
                " application/dns-message ; charset=\"utf-8\" ",
                300
            ),
            Some(300)
        );
        assert_eq!(
            cacheable_ttl(&query, &response, "application/dns-message", 0),
            None
        );

        let huge = build_response(&raw_query, u32::MAX);
        assert_eq!(
            cacheable_ttl(&query, &huge, "application/dns-message", 300),
            Some(300)
        );
        assert_eq!(
            cacheable_ttl(&query, &huge, "application/dns-message", u32::MAX),
            Some(u32::MAX)
        );
    }

    #[test]
    fn cacheable_ttl_rejects_foreign_or_invalid_responses() {
        let raw_query = make_query(0x1234);
        let query = parse_query(&raw_query).unwrap();
        let response = build_response(&raw_query, 300);

        let mut wrong_id = response.clone();
        wrong_id[1] ^= 1;
        let mut wrong_question = response.clone();
        wrong_question[13] = b'w';
        let mut query_not_response = response.clone();
        query_not_response[2] &= 0x7f;
        let mut truncated = response.clone();
        truncated[2] |= 0x02;
        let mut wrong_qdcount = response.clone();
        wrong_qdcount[5] = 0;
        let mut wrong_rcode = response.clone();
        wrong_rcode[3] = (wrong_rcode[3] & 0xf0) | 2;

        let cases = [
            ("wrong content type", response.clone(), "text/html", 300),
            ("empty content type", response.clone(), "", 300),
            (
                "wrong media type",
                response.clone(),
                "application/dns-message-ish",
                300,
            ),
            (
                "bad parameter",
                response.clone(),
                "application/dns-message; charset",
                300,
            ),
            (
                "bad quoted parameter",
                response.clone(),
                "application/dns-message; charset=\"x",
                300,
            ),
            ("wrong id", wrong_id, "application/dns-message", 300),
            (
                "wrong question",
                wrong_question,
                "application/dns-message",
                300,
            ),
            (
                "not a response",
                query_not_response,
                "application/dns-message",
                300,
            ),
            ("TC set", truncated, "application/dns-message", 300),
            (
                "wrong qdcount",
                wrong_qdcount,
                "application/dns-message",
                300,
            ),
            ("wrong rcode", wrong_rcode, "application/dns-message", 300),
            (
                "zero ttl",
                build_response(&raw_query, 0),
                "application/dns-message",
                300,
            ),
            (
                "short body",
                response[..response.len() - 1].to_vec(),
                "application/dns-message",
                300,
            ),
        ];

        for (name, body, content_type, max_ttl) in cases {
            assert_eq!(
                cacheable_ttl(&query, &body, content_type, max_ttl),
                None,
                "{name}"
            );
        }
    }

    #[test]
    fn cacheable_ttl_handles_nxdomain_and_opt_only_responses() {
        let raw_query = make_query(0x1234);
        let query = parse_query(&raw_query).unwrap();
        let qlen = question_len(&raw_query);

        let mut nxdomain = vec![0x12, 0x34, 0x81, 0x83, 0, 1, 0, 0, 0, 0, 0, 0];
        nxdomain.extend_from_slice(&raw_query[12..12 + qlen]);
        assert_eq!(
            cacheable_ttl(&query, &nxdomain, "application/dns-message", 300),
            None
        );

        push_rr(&mut nxdomain, 8, &[0xc0, 0x0c], 6, 1, 60, &[0; 22]);
        assert_eq!(
            cacheable_ttl(&query, &nxdomain, "application/dns-message", 300),
            Some(60)
        );

        let mut opt_only = vec![0x12, 0x34, 0x81, 0x80, 0, 1, 0, 0, 0, 0, 0, 0];
        opt_only.extend_from_slice(&raw_query[12..12 + qlen]);
        push_rr(&mut opt_only, 10, &[0], TYPE_OPT, 1232, 0x8000_0000, &[]);
        assert_eq!(
            cacheable_ttl(&query, &opt_only, "application/dns-message", 300),
            None
        );
    }

    #[test]
    fn malformed_inputs_never_panic() {
        let query = parse_query(&make_query(1)).unwrap();
        let valid_response = build_response(&make_query(1), 300);
        let mut inputs = vec![vec![], vec![0], vec![0xff; 12], vec![0xff; 64]];

        for cut in 0..=valid_response.len() {
            inputs.push(valid_response[..cut].to_vec());
        }
        for index in 0..valid_response.len() {
            let mut mutated = valid_response.clone();
            mutated[index] = 0xff;
            inputs.push(mutated);
        }

        for input in inputs {
            let _ = parse_query(&input);
            let _ = dns_min_ttl(&input);
            let _ = decrement_ttls(&input, 1);
            let _ = rewrite_cached_response(&input, 1, 2);
            let _ = cacheable_ttl(&query, &input, "application/dns-message", 300);
        }
    }
}
