//! PROPFIND multistatus parsing. Matches elements by local name, so any
//! namespace prefix (`d:`, `D:`, none) works; only `200` propstats count.

use quick_xml::Reader;
use quick_xml::events::Event;

use crate::DavError;

/// One resource from a PROPFIND listing.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Entry {
    /// Decoded path relative to the DAV root, no leading/trailing `/`; `""` is
    /// the root itself. As the server spells it (not normalized).
    pub path: String,
    pub is_dir: bool,
    pub size: u64,
    /// `getlastmodified` as unix seconds (1-second resolution on Hubzilla).
    pub mtime: Option<i64>,
    /// `getetag`, quotes included. On Hubzilla a stable resource id, **not** a
    /// content version (API-ASSUMPTIONS §10a).
    pub etag: Option<String>,
    pub content_type: Option<String>,
}

/// Parses a 207 body. `base` is the decoded URL path of the DAV root
/// (e.g. `/dav/alice`); hrefs outside it are skipped.
pub fn parse_multistatus(xml: &str, base: &str) -> Result<Vec<Entry>, DavError> {
    let mut reader = Reader::from_str(xml);
    let mut out = Vec::new();
    // Current <response>: href + props of the 200 propstat(s).
    let mut href = String::new();
    let mut cur = Entry::default();
    let mut pending = Entry::default(); // props of the propstat being read
    let mut status_ok = false;
    let mut text = String::new();
    let mut path: Vec<String> = Vec::new();

    loop {
        match reader
            .read_event()
            .map_err(|e| DavError::Xml(e.to_string()))?
        {
            Event::Start(e) => {
                let name = local(e.local_name().as_ref());
                if name == "response" {
                    href.clear();
                    cur = Entry::default();
                } else if name == "propstat" {
                    pending = Entry::default();
                    status_ok = false;
                }
                path.push(name);
                text.clear();
            }
            Event::Empty(e) => {
                let name = local(e.local_name().as_ref());
                if name == "collection" && path.last().is_some_and(|p| p == "resourcetype") {
                    pending.is_dir = true;
                }
            }
            Event::Text(t) => text.push_str(&t.into_inner()),
            Event::GeneralRef(r) => {
                let c = match r
                    .resolve_char_ref()
                    .map_err(|e| DavError::Xml(e.to_string()))?
                {
                    Some(c) => Some(c),
                    None => match r.into_inner().as_ref() {
                        "amp" => Some('&'),
                        "lt" => Some('<'),
                        "gt" => Some('>'),
                        "quot" => Some('"'),
                        "apos" => Some('\''),
                        _ => None,
                    },
                };
                if let Some(c) = c {
                    text.push(c);
                }
            }
            Event::End(e) => {
                let name = local(e.local_name().as_ref());
                path.pop();
                let t = text.trim().to_owned();
                match name.as_str() {
                    "href" => href = t,
                    "status" => status_ok = t.split_whitespace().nth(1) == Some("200"),
                    "getetag" if !t.is_empty() => pending.etag = Some(t),
                    "getlastmodified" => pending.mtime = parse_http_date(&t),
                    "getcontentlength" => pending.size = t.parse().unwrap_or(0),
                    "getcontenttype" if !t.is_empty() => pending.content_type = Some(t),
                    "propstat" if status_ok => merge(&mut cur, std::mem::take(&mut pending)),
                    "response" => {
                        let decoded = crate::paths::decode_percent(&href);
                        // hrefs may be absolute URLs; keep only the path.
                        let p = match decoded.find("://") {
                            Some(i) => decoded[i + 3..]
                                .find('/')
                                .map_or(String::new(), |j| decoded[i + 3 + j..].to_owned()),
                            None => decoded,
                        };
                        if let Some(rel) = strip_base(&p, base) {
                            cur.path = rel;
                            out.push(std::mem::take(&mut cur));
                        }
                    }
                    _ => {}
                }
                text.clear();
            }
            Event::Eof => break,
            _ => {}
        }
    }
    Ok(out)
}

fn local(name: &str) -> String {
    name.to_ascii_lowercase()
}

fn merge(into: &mut Entry, from: Entry) {
    into.is_dir |= from.is_dir;
    if from.size > 0 {
        into.size = from.size;
    }
    into.mtime = into.mtime.or(from.mtime);
    into.etag = into.etag.take().or(from.etag);
    into.content_type = into.content_type.take().or(from.content_type);
}

fn strip_base(path: &str, base: &str) -> Option<String> {
    let base = base.trim_end_matches('/');
    let rest = path.strip_prefix(base)?;
    if !(rest.is_empty() || rest.starts_with('/')) {
        return None; // `/dav/alice2` is not under `/dav/alice`
    }
    Some(rest.trim_matches('/').to_owned())
}

/// RFC 1123 date (`Sun, 22 Nov 2026 17:06:08 GMT`) → unix seconds.
pub fn parse_http_date(s: &str) -> Option<i64> {
    let parts: Vec<&str> = s.split_whitespace().collect();
    let [_, day, mon, year, time, _gmt] = parts.as_slice() else {
        return None;
    };
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let m = MONTHS.iter().position(|x| x.eq_ignore_ascii_case(mon))? as i64 + 1;
    let (d, y): (i64, i64) = (day.parse().ok()?, year.parse().ok()?);
    let hms: Vec<i64> = time
        .split(':')
        .map(|x| x.parse().ok())
        .collect::<Option<_>>()?;
    let [h, mi, se] = hms.as_slice() else {
        return None;
    };
    // Days from civil (Howard Hinnant's algorithm).
    let y2 = if m <= 2 { y - 1 } else { y };
    let era = y2.div_euclid(400);
    let yoe = y2 - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400 + h * 3600 + mi * 60 + se)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> String {
        std::fs::read_to_string(format!(
            "{}/../../fixtures/dav/{name}",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap()
    }

    #[test]
    fn http_dates() {
        assert_eq!(parse_http_date("Thu, 01 Jan 1970 00:00:00 GMT"), Some(0));
        assert_eq!(
            parse_http_date("Sun, 22 Nov 2026 17:06:08 GMT"),
            Some(1_795_367_168)
        );
        assert_eq!(
            parse_http_date("Tue, 29 Feb 2028 12:00:00 GMT"),
            Some(1_835_438_400)
        );
        assert_eq!(parse_http_date("garbage"), None);
    }

    #[test]
    fn parses_real_hubzilla_listing() {
        let es =
            parse_multistatus(&fixture("propfind-spike-depth1.xml"), "/dav/utsuktaspike").unwrap();
        assert_eq!(es.len(), 10);
        let root = &es[0];
        assert_eq!(root.path, "utsukta-spike");
        assert!(
            root.is_dir && root.etag.is_none(),
            "collections have no etag"
        );
        let big = es.iter().find(|e| e.path.ends_with("big.bin")).unwrap();
        assert_eq!(big.size, 3_000_000);
        assert!(!big.is_dir);
        assert_eq!(
            big.etag.as_deref(),
            Some("\"3bbd5a6d-aa0a-4ef4-86b7-3fc979eac54b\"")
        );
        assert_eq!(big.mtime, parse_http_date("Sun, 22 Nov 2026 17:06:07 GMT"));
        // Percent-encoded lowercase hex, NFC and NFD spellings kept as sent.
        assert!(es.iter().any(|e| e.path == "utsukta-spike/Ünïcödé.txt"));
        assert!(
            es.iter()
                .any(|e| e.path == "utsukta-spike/U\u{308}ni\u{308}co\u{308}de\u{301}-nfd.txt")
        );
        assert!(es.iter().any(|e| e.path == "utsukta-spike/with space.txt"));
    }

    #[test]
    fn root_and_404_propstats() {
        let es =
            parse_multistatus(&fixture("propfind-root-depth0.xml"), "/dav/utsuktaspike/").unwrap();
        assert_eq!(es.len(), 1);
        assert_eq!(es[0].path, "");
        assert!(es[0].is_dir);
        assert_eq!(es[0].mtime, None, "only 200 propstats count");
        assert!(
            parse_multistatus("<x", "/").is_err()
                || parse_multistatus("<x", "/").unwrap().is_empty()
        );
        assert!(
            parse_multistatus(&fixture("propfind-root-depth0.xml"), "/dav/other")
                .unwrap()
                .is_empty()
        );
    }
}
