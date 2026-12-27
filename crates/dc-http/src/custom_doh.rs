use std::net::Ipv4Addr;

const A: u16 = 1;
const CNAME: u16 = 5;
const IN: u16 = 1;
const HEADER_LEN: usize = 12;
const QUERY_ID: u16 = 0;

pub(super) fn ipv4_query(host: &str) -> Option<Vec<u8>> {
    if host.is_empty() || host.len() > 253 {
        return None;
    }
    let mut packet = vec![0, 0, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0];
    for label in host.split('.') {
        if label.is_empty()
            || label.len() > 63
            || !label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return None;
        }
        packet.push(label.len() as u8);
        packet.extend_from_slice(label.as_bytes());
    }
    packet.push(0);
    packet.extend_from_slice(&A.to_be_bytes());
    packet.extend_from_slice(&IN.to_be_bytes());
    Some(packet)
}

fn take<'a>(packet: &'a [u8], at: &mut usize, size: usize) -> Option<&'a [u8]> {
    let end = at.checked_add(size)?;
    let result = packet.get(*at..end)?;
    *at = end;
    Some(result)
}

fn read_u16(packet: &[u8], at: &mut usize) -> Option<u16> {
    Some(u16::from_be_bytes(take(packet, at, 2)?.try_into().ok()?))
}

fn read_u32(packet: &[u8], at: &mut usize) -> Option<u32> {
    Some(u32::from_be_bytes(take(packet, at, 4)?.try_into().ok()?))
}

fn read_name(packet: &[u8], at: &mut usize) -> Option<String> {
    let mut cursor = *at;
    let mut end = None;
    let mut name = String::new();
    for _ in 0..128 {
        let byte = *packet.get(cursor)?;
        match byte & 0xc0 {
            0 if byte == 0 => {
                *at = end.unwrap_or(cursor + 1);
                return Some(name);
            }
            0 => {
                cursor += 1;
                let label = take(packet, &mut cursor, usize::from(byte))?;
                if !label
                    .iter()
                    .all(|&b| b.is_ascii_alphanumeric() || b == b'-')
                {
                    return None;
                }
                if !name.is_empty() {
                    name.push('.');
                }
                if name.len() + label.len() > 253 {
                    return None;
                }
                name.extend(label.iter().map(|b| char::from(b.to_ascii_lowercase())));
            }
            0xc0 => {
                let next = *packet.get(cursor + 1)?;
                let pointer = (usize::from(byte & 0x3f) << 8) | usize::from(next);
                if pointer < HEADER_LEN || pointer >= cursor {
                    return None;
                }
                end.get_or_insert(cursor + 2);
                cursor = pointer;
            }
            _ => return None,
        }
    }
    None
}

pub(super) fn parse_ipv4_response(packet: &[u8], host: &str) -> Option<(Vec<Ipv4Addr>, u32)> {
    let mut at = 0;
    if read_u16(packet, &mut at)? != QUERY_ID {
        return None;
    }
    let flags = read_u16(packet, &mut at)?;
    if flags & 0xfa0f != 0x8000 || read_u16(packet, &mut at)? != 1 {
        return None;
    }
    let count = read_u16(packet, &mut at)?;
    at = HEADER_LEN;
    if read_name(packet, &mut at)?.as_str() != host
        || read_u16(packet, &mut at)? != A
        || read_u16(packet, &mut at)? != IN
    {
        return None;
    }

    let mut addresses = Vec::new();
    let mut aliases = Vec::new();
    for _ in 0..count {
        let owner = read_name(packet, &mut at)?;
        let kind = read_u16(packet, &mut at)?;
        let class = read_u16(packet, &mut at)?;
        let ttl = read_u32(packet, &mut at)?;
        let size = usize::from(read_u16(packet, &mut at)?);
        let mut payload = at;
        let bytes = take(packet, &mut at, size)?;
        match (class, kind) {
            (IN, A) => {
                let octets: [u8; 4] = bytes.try_into().ok()?;
                addresses.push((owner, Ipv4Addr::from(octets), ttl));
            }
            (IN, CNAME) => {
                let alias = read_name(packet, &mut payload)?;
                if payload != at || alias.is_empty() {
                    return None;
                }
                aliases.push((owner, alias, ttl));
            }
            _ => {}
        }
    }

    let mut name = host;
    let mut ttl = u32::MAX;
    for _ in 0..=16 {
        let mut results = Vec::new();
        for (owner, address, record_ttl) in &addresses {
            if owner == name {
                ttl = ttl.min(*record_ttl);
                if !results.contains(address) {
                    results.push(*address);
                }
            }
        }
        if !results.is_empty() {
            return Some((results, ttl));
        }
        let (_, alias, record_ttl) = aliases.iter().find(|(owner, _, _)| owner == name)?;
        ttl = ttl.min(*record_ttl);
        name = alias;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOST: &str = "discord.com";
    fn response_with_answers(count: u16) -> Vec<u8> {
        let mut response = ipv4_query(HOST).unwrap();
        response[2..4].copy_from_slice(&[0x81, 0x80]);
        response[6..8].copy_from_slice(&count.to_be_bytes());
        response
    }

    fn answer(packet: &mut Vec<u8>, owner: &[u8], kind: u16, ttl: u32, data: &[u8]) {
        packet.extend_from_slice(owner);
        packet.extend_from_slice(&kind.to_be_bytes());
        packet.extend_from_slice(&IN.to_be_bytes());
        packet.extend_from_slice(&ttl.to_be_bytes());
        packet.extend_from_slice(&(data.len() as u16).to_be_bytes());
        packet.extend_from_slice(data);
    }

    #[test]
    fn reads_a_records_owned_by_the_question() {
        let mut response = response_with_answers(2);
        answer(&mut response, b"\x07example\x03net\0", A, 6, &[9, 9, 9, 9]);
        answer(&mut response, b"\xc0\x0c", A, 30, &[1, 1, 1, 1]);
        assert_eq!(
            parse_ipv4_response(&response, HOST),
            Some((vec![Ipv4Addr::new(1, 1, 1, 1)], 30))
        );
        assert!(parse_ipv4_response(&response, "other.discord.com").is_none());
    }

    #[test]
    fn resolves_compressed_aliases_with_the_shortest_ttl() {
        let mut response = response_with_answers(2);
        answer(&mut response, b"\xc0\x0c", CNAME, 20, b"\x03cdn\xc0\x0c");
        answer(&mut response, b"\x03cdn\xc0\x0c", A, 40, &[1, 0, 0, 1]);
        assert_eq!(
            parse_ipv4_response(&response, HOST),
            Some((vec![Ipv4Addr::new(1, 0, 0, 1)], 20))
        );
    }

    #[test]
    fn rejects_truncated_or_invalid_responses() {
        let mut response = response_with_answers(1);
        answer(&mut response, b"\xc0\x0c", A, 30, &[1, 1, 1, 1]);
        for end in 0..response.len() {
            assert!(parse_ipv4_response(&response[..end], HOST).is_none());
        }
        response[3] = 0x83;
        assert!(parse_ipv4_response(&response, HOST).is_none());
        assert!(ipv4_query("not..valid").is_none());
    }
}
