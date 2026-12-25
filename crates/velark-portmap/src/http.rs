//! Just enough HTTP and XML for a router, all of it bounded. Redirects are not followed and
//! entities are not expanded.
use crate::Error;
use std::{
    net::{Ipv4Addr, SocketAddrV4},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    time::timeout,
};

/// Larger than the description of any router.
pub const MAX: usize = 128 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Url {
    pub addr: SocketAddrV4,
    pub path: String,
}

/// Whether text may stand in a request line.
fn plain(text: &str) -> bool {
    text.len() <= 512 && text.bytes().all(|b| b.is_ascii_graphic())
}

/// `http://1.2.3.4:5/path`, with a literal address so that no name is looked up.
pub fn url(text: &str) -> Option<Url> {
    let rest = text.strip_prefix("http://").filter(|_| plain(text))?;
    let (host, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    let (ip, port) = host.split_once(':').unwrap_or((host, "80"));
    let ip: Ipv4Addr = ip.parse().ok()?;
    let port: u16 = port.parse().ok().filter(|p| *p != 0)?;
    let path = if path.is_empty() { "/" } else { path };
    Some(Url {
        addr: SocketAddrV4::new(ip, port),
        path: path.into(),
    })
}

/// A reference in a description, which must stay on the same router.
pub fn join(base: &Url, reference: &str) -> Option<Url> {
    if reference.starts_with("http://") {
        return url(reference).filter(|u| u.addr.ip() == base.addr.ip());
    }
    if !plain(reference) || reference.contains("://") || reference.starts_with("//") {
        return None;
    }
    let slash = if reference.starts_with('/') { "" } else { "/" };
    Some(Url {
        addr: base.addr,
        path: format!("{slash}{reference}"),
    })
}

/// One request on a connection of its own. Returns the status, the body and our address.
pub async fn send(
    url: &Url,
    head: &str,
    body: &str,
    wait: Duration,
) -> Result<(u16, String, Ipv4Addr), Error> {
    let exchange = async {
        let mut stream = TcpStream::connect(url.addr).await?;
        let std::net::IpAddr::V4(me) = stream.local_addr()?.ip() else {
            return Err(Error::BadReply("not IPv4"));
        };
        let method = if body.is_empty() { "GET" } else { "POST" };
        let request = format!(
            "{method} {} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\
             Content-Length: {}\r\n{head}\r\n{body}",
            url.path,
            url.addr,
            body.len()
        );
        stream.write_all(request.as_bytes()).await?;
        let mut bytes = vec![];
        let mut chunk = [0; 4096];
        loop {
            let n = stream.read(&mut chunk).await?;
            bytes.extend_from_slice(&chunk[..n]);
            if bytes.len() > MAX {
                return Err(Error::BadReply("too long"));
            }
            if let Some((status, body)) = response(&bytes, n == 0)? {
                return Ok((status, body, me));
            }
            if n == 0 {
                return Err(Error::BadReply("cut off"));
            }
        }
    };
    let answered = timeout(wait, exchange).await;
    answered.unwrap_or(Err(Error::BadReply("too slow")))
}

/// The status and body once all of it is there. `ended` says that no more will come.
pub fn response(bytes: &[u8], ended: bool) -> Result<Option<(u16, String)>, Error> {
    let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") else {
        return Ok(None);
    };
    let head = String::from_utf8_lossy(&bytes[..end]).to_ascii_lowercase();
    let status = head
        .strip_prefix("http/1.")
        .and_then(|rest| rest.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .ok_or(Error::BadReply("not HTTP"))?;
    let header = |name: &str| {
        let mut lines = head.lines().skip(1);
        lines.find_map(|l| {
            Some(
                l.split_once(':')
                    .filter(|(n, _)| n.trim() == name)?
                    .1
                    .trim(),
            )
        })
    };
    let rest = &bytes[end + 4..];
    let body = if header("transfer-encoding").is_some_and(|v| v.contains("chunked")) {
        dechunk(rest)?
    } else if let Some(length) = header("content-length") {
        let length: usize = length.parse().map_err(|_| Error::BadReply("bad length"))?;
        if length > MAX {
            return Err(Error::BadReply("too long"));
        }
        rest.get(..length).map(<[u8]>::to_vec)
    } else {
        ended.then(|| rest.to_vec())
    };
    Ok(body.map(|b| (status, String::from_utf8_lossy(&b).into_owned())))
}

/// `None` until the last chunk is there.
fn dechunk(mut rest: &[u8]) -> Result<Option<Vec<u8>>, Error> {
    let mut body = vec![];
    loop {
        let Some(end) = rest.windows(2).position(|w| w == b"\r\n") else {
            return Ok(None);
        };
        let size = std::str::from_utf8(&rest[..end]).ok();
        let size = size
            .and_then(|s| usize::from_str_radix(s.split(';').next()?.trim(), 16).ok())
            .filter(|size| *size <= MAX)
            .ok_or(Error::BadReply("bad chunk"))?;
        if size == 0 {
            return Ok(Some(body));
        }
        let Some(data) = rest.get(end + 2..end + 2 + size) else {
            return Ok(None);
        };
        body.extend_from_slice(data);
        rest = rest.get(end + 4 + size..).unwrap_or_default();
    }
}

/// The next tag at or after `from`: where it starts and ends, its name without the
/// namespace, and whether it closes.
fn tag(xml: &str, from: usize) -> Option<(usize, usize, &str, bool)> {
    let start = from + xml.get(from..)?.find('<')?;
    let end = start + xml[start..].find('>')? + 1;
    let inner = &xml[start + 1..end - 1];
    let (inner, closes) = inner
        .strip_prefix('/')
        .map_or((inner, false), |rest| (rest, true));
    let name = inner.split([' ', '\t', '\r', '\n', '/']).next()?;
    let name = name.rsplit(':').next()?;
    Some((start, end, name, closes))
}

/// What stands inside each element of this name, which must not nest in itself. Empty ones
/// like `<a/>` are passed over. It stops at
/// the first that is not closed, so that the time stays in proportion to the text.
pub fn elements<'a>(xml: &'a str, wanted: &'a str) -> impl Iterator<Item = &'a str> {
    let mut at = 0;
    std::iter::from_fn(move || {
        loop {
            let (_, inside, name, closes) = tag(xml, at)?;
            at = inside;
            let empty = xml[..inside].ends_with("/>");
            if closes || empty || name != wanted {
                continue;
            }
            loop {
                let (start, end, name, closes) = tag(xml, at)?;
                at = end;
                if closes && name == wanted {
                    return Some(&xml[inside..start]);
                }
            }
        }
    })
}

/// The text of the first element of this name. Nothing if it holds tags or entities.
pub fn text<'a>(xml: &'a str, name: &'a str) -> Option<&'a str> {
    let inside = elements(xml, name).next()?.trim();
    (!inside.contains(['<', '&'])).then_some(inside)
}

pub fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c => out.push(c),
        }
    }
    out
}
