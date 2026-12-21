use crate::error::{Error, Result};
use sha1::{Digest, Sha1};

// Hash the original info bytes, never a re-encoded dictionary. Reject noncanonical
// bencoding and bound nesting before any torrent reaches qBittorrent.
fn bad() -> Error {
    Error::invalid("Malformed or unsupported v1 torrent metainfo")
}
fn string<'a>(d: &'a [u8], p: &mut usize) -> Result<&'a [u8]> {
    let start = *p;
    while d.get(*p).is_some_and(u8::is_ascii_digit) {
        *p += 1;
    }
    if *p == start || d.get(*p) != Some(&b':') || (*p - start > 1 && d[start] == b'0') {
        return Err(bad());
    }
    let len = std::str::from_utf8(&d[start..*p])
        .map_err(|_| bad())?
        .parse::<usize>()
        .map_err(|_| bad())?;
    *p += 1;
    let end = p
        .checked_add(len)
        .filter(|n| *n <= d.len())
        .ok_or_else(bad)?;
    let s = &d[*p..end];
    *p = end;
    Ok(s)
}
fn value(d: &[u8], p: &mut usize, depth: u8) -> Result<()> {
    if depth > 32 {
        return Err(bad());
    }
    match d.get(*p) {
        Some(b'0'..=b'9') => {
            string(d, p)?;
        }
        Some(b'i') => {
            *p += 1;
            let start = *p;
            while d.get(*p).is_some_and(|c| *c != b'e') {
                *p += 1;
            }
            let s = std::str::from_utf8(d.get(start..*p).ok_or_else(bad)?).map_err(|_| bad())?;
            let n = s.parse::<i64>().map_err(|_| bad())?;
            if s != n.to_string() {
                return Err(bad());
            }
            if d.get(*p) != Some(&b'e') {
                return Err(bad());
            }
            *p += 1;
        }
        Some(b'l' | b'd') => {
            let dict = d[*p] == b'd';
            *p += 1;
            let mut prev: Option<&[u8]> = None;
            while d.get(*p) != Some(&b'e') {
                if dict {
                    let k = string(d, p)?;
                    if prev.is_some_and(|s| s >= k) {
                        return Err(bad());
                    }
                    prev = Some(k);
                }
                value(d, p, depth + 1)?;
            }
            *p += 1;
        }
        _ => return Err(bad()),
    }
    Ok(())
}
fn info_bytes(data: &[u8]) -> Result<&[u8]> {
    if data.first() != Some(&b'd') {
        return Err(bad());
    }
    let mut p = 1;
    let mut info = None;
    let mut prev: Option<&[u8]> = None;
    while data.get(p) != Some(&b'e') {
        let k = string(data, &mut p)?;
        if prev.is_some_and(|s| s >= k) {
            return Err(bad());
        }
        prev = Some(k);
        let start = p;
        value(data, &mut p, 0)?;
        if k == b"info" {
            if data[start] != b'd' {
                return Err(bad());
            }
            info = Some(&data[start..p]);
        }
    }
    if p + 1 != data.len() {
        return Err(bad());
    }
    let info = info.ok_or_else(bad)?;
    Ok(info)
}

/// Accept only a single Share Island announce URL and a private v1 swarm.
pub fn private_hash(data: &[u8]) -> Result<String> {
    let info = info_bytes(data)?;
    let mut p = 1;
    let mut announce = false;
    while data[p] != b'e' {
        match string(data, &mut p)? {
            b"announce" => {
                let url = string(data, &mut p)?;
                announce = url.strip_prefix(b"https://shareisland.org/announce/").is_some_and(|key|
                    !key.is_empty() && key.iter().all(|c| c.is_ascii_alphanumeric() || b"-_".contains(c)));
            }
            b"announce-list" | b"url-list" | b"httpseeds" | b"nodes" => return Err(bad()),
            _ => value(data, &mut p, 0)?,
        }
    }
    let mut p = 1;
    let mut private = false;
    while info[p] != b'e' {
        if string(info, &mut p)? == b"private" {
            private = length(info, &mut p)? == 1;
        } else {
            value(info, &mut p, 0)?;
        }
    }
    if !announce || !private {
        return Err(Error::rejected("unsafe_torrent", "Expected a private Share Island torrent"));
    }
    info_hash(info)
}

fn info_hash(info: &[u8]) -> Result<String> {
    // v2-only torrents need a different hash algorithm and are deliberately rejected.
    let mut p = 1;
    let mut has_pieces = false;
    while info.get(p) != Some(&b'e') {
        let key = string(info, &mut p)?;
        if key == b"pieces" {
            let pieces = string(info, &mut p)?;
            if pieces.is_empty() || pieces.len() % 20 != 0 {
                return Err(bad());
            }
            has_pieces = true;
        } else {
            value(info, &mut p, 0)?;
        }
    }
    if !has_pieces {
        return Err(bad());
    }
    Ok(hex::encode(Sha1::digest(info)))
}
fn length(data: &[u8], p: &mut usize) -> Result<u64> {
    if data.get(*p) != Some(&b'i') {
        return Err(bad());
    }
    let start = *p + 1;
    value(data, p, 0)?;
    std::str::from_utf8(&data[start..*p - 1])
        .map_err(|_| bad())?
        .parse()
        .map_err(|_| bad())
}
fn utf8(b: &[u8]) -> Result<String> {
    String::from_utf8(b.to_vec()).map_err(|_| bad())
}

/// Real (non-padding) files as "root/dir/file" paths with byte lengths.
/// Callers match them to qBittorrent by path, never by position. All bencoding was
/// validated by info_bytes before this walk.
pub fn files(data: &[u8]) -> Result<Vec<(String, u64)>> {
    let info = info_bytes(data)?;
    let mut p = 1;
    let mut name = None;
    let mut single = None;
    let mut entries: Option<Vec<(Vec<String>, u64)>> = None;
    while info.get(p) != Some(&b'e') {
        let key = string(info, &mut p)?;
        match key {
            b"name" => name = Some(utf8(string(info, &mut p)?)?),
            b"length" => single = Some(length(info, &mut p)?),
            b"files" => {
                if info.get(p) != Some(&b'l') {
                    return Err(bad());
                }
                p += 1;
                let mut list = Vec::new();
                while info.get(p) != Some(&b'e') {
                    if info.get(p) != Some(&b'd') {
                        return Err(bad());
                    }
                    p += 1;
                    let (mut size, mut path, mut pad) = (None, None, false);
                    while info.get(p) != Some(&b'e') {
                        match string(info, &mut p)? {
                            b"length" => size = Some(length(info, &mut p)?),
                            // BEP 47 padding files are invisible in qBittorrent.
                            b"attr" => pad = string(info, &mut p)?.contains(&b'p'),
                            b"path" => {
                                if info.get(p) != Some(&b'l') {
                                    return Err(bad());
                                }
                                p += 1;
                                let mut parts = Vec::new();
                                while info.get(p) != Some(&b'e') {
                                    parts.push(utf8(string(info, &mut p)?)?);
                                }
                                p += 1;
                                path = Some(parts);
                            }
                            _ => value(info, &mut p, 0)?,
                        }
                    }
                    p += 1;
                    let (path, size) = (path.ok_or_else(bad)?, size.ok_or_else(bad)?);
                    if !pad && path.first().is_none_or(|f| f != ".pad") {
                        list.push((path, size));
                    }
                    if list.len() > 5000 {
                        return Err(Error::rejected("too_many_files", "Torrent lists more than 5000 files"));
                    }
                }
                p += 1;
                entries = Some(list);
            }
            _ => value(info, &mut p, 0)?,
        }
    }
    let name = name.ok_or_else(bad)?;
    let out = match (single, entries) {
        (Some(len), None) => vec![(name, len)],
        (None, Some(list)) if !list.is_empty() => list
            .into_iter()
            .map(|(parts, len)| (format!("{name}/{}", parts.join("/")), len))
            .collect(),
        _ => return Err(bad()),
    };
    if out.iter().any(|(path, _)| path.split('/').any(|part| matches!(part, "" | "." | "..")
        || part.contains('\\') || part.chars().any(char::is_control))) {
        return Err(bad());
    }
    Ok(out)
}

#[cfg(test)]
pub mod tests {
    use super::*;
    /// Minimal valid multi-file metainfo for tests.
    pub fn sample(name: &str, files: &[(&str, u64)]) -> Vec<u8> {
        fn s(b: &mut Vec<u8>, v: &str) {
            b.extend(format!("{}:{v}", v.len()).as_bytes());
        }
        let mut info = Vec::new();
        info.extend(b"d5:filesl");
        for (path, len) in files {
            info.extend(format!("d6:lengthi{len}e4:pathl").as_bytes());
            for part in path.split('/') {
                s(&mut info, part);
            }
            info.extend(b"ee");
        }
        info.extend(b"e4:name");
        s(&mut info, name);
        info.extend(b"12:piece lengthi262144e6:pieces20:aaaaaaaaaaaaaaaaaaaae");
        let mut t = b"d8:announce14:http://tracker4:info".to_vec();
        t.extend(info);
        t.push(b'e');
        t
    }
    #[test]
    fn only_private_share_island_torrents() {
        let public = sample("Film", &[("Film.mkv", 123)]);
        assert!(private_hash(&public).is_err());
        let build = |url: &str, extra: &str, flag: u8| {
            let info = info_bytes(&public).unwrap();
            let mut data = format!("d8:announce{}:{url}{extra}4:info", url.len()).into_bytes();
            data.extend(&info[..info.len()-1]);
            data.extend(format!("7:privatei{flag}eee").bytes());
            data
        };
        let url = "https://shareisland.org/announce/example";
        assert!(private_hash(&build(url, "", 1)).is_ok());
        assert!(private_hash(&build(url, "", 0)).is_err());
        assert!(private_hash(&build("https://shareisland.org.example/announce/x", "", 1)).is_err());
        assert!(private_hash(&build(url, "13:announce-listle", 1)).is_err());
        assert!(files(&sample("Film", &[("../file", 123)])).is_err());
    }
    #[test]
    fn lists_files_in_metainfo_order() {
        let t = sample("Movie", &[("Movie.mkv", 5), ("Sample/s.mkv", 2), ("info.nfo", 1)]);
        assert_eq!(
            files(&t).unwrap(),
            vec![("Movie/Movie.mkv".into(), 5), ("Movie/Sample/s.mkv".into(), 2), ("Movie/info.nfo".into(), 1)]
        );
        assert_eq!(info_hash(info_bytes(&t).unwrap()).unwrap().len(), 40);
        assert!(files(b"d4:infod4:name1:xee").is_err());
        let padded = sample("M", &[("M.mkv", 5), (".pad/3", 3), ("b.srt", 1)]);
        assert_eq!(files(&padded).unwrap().len(), 2);
        assert!(private_hash(b"de").is_err());
    }
}
