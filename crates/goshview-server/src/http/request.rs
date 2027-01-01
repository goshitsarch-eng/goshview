//! Reading requests: a strict head parser over `httparse`, and bodies framed
//! by length or chunks, all with deadlines.

use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

use zeroize::{Zeroize, Zeroizing};

use crate::config::Limits;

const LARGEST_HEAD: usize = 64 * 1024;
const LONGEST_LINE: usize = 4096;
const MOST_HEADERS: usize = 64;
const LONGEST_TARGET: usize = 2047;
const LONGEST_PATH: usize = 1023;
const LONGEST_QUERY: usize = 1023;
const LONGEST_CHUNK_LINE: usize = 128;
const LARGEST_TRAILER: usize = 8 * 1024;
const READ_SIZE: usize = 8 * 1024;

/// When reads give up: after `stall` without data, and at `at`.
#[derive(Clone, Copy)]
pub(crate) struct Deadline {
    at: Option<Instant>,
    stall: Duration,
}

impl Deadline {
    pub fn within(total: Duration, stall: Duration) -> Self {
        Self {
            at: Instant::now().checked_add(total),
            stall,
        }
    }

    fn timeout(&self) -> io::Result<Duration> {
        let left = match self.at {
            Some(at) => at.saturating_duration_since(Instant::now()),
            None => self.stall,
        };
        match left.min(self.stall) {
            Duration::ZERO => Err(io::ErrorKind::TimedOut.into()),
            timeout => Ok(timeout),
        }
    }
}

/// A connection with a read buffer.
pub(crate) struct Reader {
    stream: TcpStream,
    buffer: Vec<u8>,
    start: usize,
}

impl Reader {
    pub fn new(stream: TcpStream) -> Self {
        Self {
            stream,
            buffer: Vec::new(),
            start: 0,
        }
    }

    pub fn stream(&self) -> &TcpStream {
        &self.stream
    }

    pub fn buffered(&self) -> &[u8] {
        &self.buffer[self.start..]
    }

    fn consume(&mut self, count: usize) {
        self.start += count;
    }

    /// Drops what has been read, overwriting it: a request can carry a
    /// password.
    pub fn compact(&mut self) {
        let left = self.buffer.len() - self.start;
        self.buffer.copy_within(self.start.., 0);
        self.buffer[left..].zeroize();
        self.buffer.truncate(left);
        self.buffer.shrink_to(2 * READ_SIZE);
        self.start = 0;
    }

    fn receive(&mut self, out: &mut [u8], until: Deadline) -> io::Result<usize> {
        // An upload has a stall limit but no overall deadline. Winsock may
        // leave an already pending recv asleep after another thread shuts
        // down the socket. Start fresh reads so shutdown takes effect.
        #[cfg(windows)]
        if until.at.is_none() {
            return self.receive_upload(out, until.timeout()?);
        }
        self.stream.set_read_timeout(Some(until.timeout()?))?;
        loop {
            match self.stream.read(out) {
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                result => return result,
            }
        }
    }

    #[cfg(any(windows, test))]
    fn receive_upload(&mut self, out: &mut [u8], stall: Duration) -> io::Result<usize> {
        let start = Instant::now();
        let mut pause = Duration::from_millis(1);
        self.stream.set_nonblocking(true)?;
        let result = loop {
            let left = stall.saturating_sub(start.elapsed());
            if left.is_zero() {
                break Err(io::ErrorKind::TimedOut.into());
            }
            match self.stream.read(out) {
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    std::thread::sleep(pause.min(left));
                    pause = (pause * 2).min(Duration::from_millis(20));
                }
                result => break result,
            }
        };
        // Responses and later keep-alive requests still use blocking I/O.
        self.stream.set_nonblocking(false)?;
        result
    }

    /// Reads more into the buffer; the end of the stream is an error.
    fn fill(&mut self, until: Deadline) -> io::Result<()> {
        if self.start > 0 {
            self.compact();
        }
        let mut chunk = Zeroizing::new([0; READ_SIZE]);
        let count = self.receive(&mut chunk[..], until)?;
        if count == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        self.buffer.extend_from_slice(&chunk[..count]);
        Ok(())
    }

    /// Reads into `out`, buffered bytes first.
    fn read(&mut self, out: &mut [u8], until: Deadline) -> io::Result<usize> {
        let buffered = self.buffered();
        if buffered.is_empty() {
            return self.receive(out, until);
        }
        let count = buffered.len().min(out.len());
        out[..count].copy_from_slice(&buffered[..count]);
        self.buffer[self.start..self.start + count].zeroize();
        self.consume(count);
        Ok(count)
    }

    /// The next line, without its CRLF.
    fn line(&mut self, longest: usize, until: Deadline) -> io::Result<Vec<u8>> {
        loop {
            let buffered = self.buffered();
            if let Some(end) = buffered.iter().position(|&byte| byte == b'\n') {
                if end == 0 || buffered[end - 1] != b'\r' || end - 1 > longest {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                let line = buffered[..end - 1].to_vec();
                self.consume(end + 1);
                return Ok(line);
            }
            if buffered.len() > longest + 1 {
                return Err(io::ErrorKind::InvalidData.into());
            }
            self.fill(until)?;
        }
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        self.buffer.zeroize();
    }
}

/// How a request's body ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Framing {
    Empty,
    Length(u64),
    Chunked,
}

pub(crate) struct Head {
    pub method: String,
    /// Percent decoded.
    pub path: String,
    /// As sent.
    pub query: String,
    pub http11: bool,
    headers: Vec<(String, String)>,
}

impl Head {
    /// The first header of this name.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(header, _)| header.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    pub fn headers<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a str> {
        self.headers
            .iter()
            .filter(move |(header, _)| header.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    pub fn keep_alive(&self) -> bool {
        self.http11
            && !self
                .headers("Connection")
                .flat_map(|value| value.split(','))
                .any(|option| option.trim().eq_ignore_ascii_case("close"))
    }

    /// A query parameter, decoded.
    pub fn query_param(&self, name: &str) -> Option<String> {
        self.query.split('&').find_map(|pair| {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            (key == name).then(|| percent_decode(&value.replace('+', " ")))?
        })
    }

    pub fn cookie(&self, name: &str) -> Option<&str> {
        self.header("Cookie")?.split(';').find_map(|pair| {
            let (key, value) = pair.split_once('=')?;
            (key.trim_matches([' ', '\t']) == name).then(|| value.trim_matches([' ', '\t']))
        })
    }
}

/// Decodes `%XX`, leaving other percent signs alone. `None` for `%00` and for
/// bytes that are not UTF-8.
pub(crate) fn percent_decode(text: &str) -> Option<String> {
    let digit = |byte: &u8| char::from(*byte).to_digit(16);
    let mut bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    while let Some((&first, rest)) = bytes.split_first() {
        let decoded = match (first, rest) {
            (b'%', [high, low, ..]) => digit(high)
                .zip(digit(low))
                .map(|(high, low)| (high * 16 + low) as u8),
            _ => None,
        };
        match decoded {
            Some(0) => return None,
            Some(byte) => {
                out.push(byte);
                bytes = &rest[2..];
            }
            None => {
                out.push(first);
                bytes = rest;
            }
        }
    }
    String::from_utf8(out).ok()
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum HeadError {
    /// No complete request came: close without answering.
    Gone,
    /// Answer with this status and close.
    Status(u16),
}

impl From<io::Error> for HeadError {
    fn from(_: io::Error) -> Self {
        Self::Gone
    }
}

/// Reads the next request head, waiting `patience` for it to begin.
pub(crate) fn read_head(
    reader: &mut Reader,
    patience: Duration,
    limits: &Limits,
) -> Result<(Head, Framing), HeadError> {
    reader.compact();
    let until = Deadline::within(patience, patience);
    loop {
        // Empty lines before a request are to be ignored.
        while reader.buffered().starts_with(b"\r\n") {
            reader.consume(2);
        }
        if !matches!(reader.buffered(), [] | [b'\r']) {
            break;
        }
        reader.fill(until)?;
    }
    let until = Deadline::within(limits.head, limits.read);
    let mut scanned = 0;
    let length = loop {
        let buffered = reader.buffered();
        let mut end = None;
        while scanned < buffered.len() {
            if buffered[scanned] == b'\n' {
                if scanned == 0 || buffered[scanned - 1] != b'\r' {
                    return Err(HeadError::Status(400));
                }
                if buffered[..=scanned].ends_with(b"\r\n\r\n") {
                    end = Some(scanned + 1);
                    break;
                }
            }
            scanned += 1;
        }
        if end.unwrap_or(buffered.len()) > LARGEST_HEAD {
            return Err(HeadError::Status(431));
        }
        match end {
            Some(end) => break end,
            None => reader.fill(until)?,
        }
    };
    let parsed = parse_head(&reader.buffered()[..length]);
    reader.consume(length);
    parsed.map_err(HeadError::Status)
}

fn parse_head(bytes: &[u8]) -> Result<(Head, Framing), u16> {
    if bytes
        .split(|&byte| byte == b'\n')
        .any(|line| line.len() > LONGEST_LINE + 1)
    {
        return Err(431);
    }
    let mut headers = [httparse::EMPTY_HEADER; MOST_HEADERS];
    let mut request = httparse::Request::new(&mut headers);
    match request.parse(bytes) {
        Ok(httparse::Status::Complete(length)) if length == bytes.len() => {}
        Err(httparse::Error::TooManyHeaders) => return Err(431),
        _ => return Err(400),
    }
    let (Some(method), Some(target), Some(version)) =
        (request.method, request.path, request.version)
    else {
        return Err(400);
    };
    if !(1..=15).contains(&method.len()) || !method.bytes().all(|b| b.is_ascii_uppercase()) {
        return Err(400);
    }
    if !target.starts_with('/')
        || target.len() > LONGEST_TARGET
        || target.bytes().any(|b| b <= b' ' || b == 0x7f)
    {
        return Err(400);
    }
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let path = percent_decode(path)
        .filter(|path| path.len() <= LONGEST_PATH)
        .ok_or(400_u16)?;
    if query.len() > LONGEST_QUERY {
        return Err(400);
    }
    let head = Head {
        method: method.to_owned(),
        path,
        query: query.to_owned(),
        http11: version == 1,
        headers: request
            .headers
            .iter()
            .map(|header| {
                let value = String::from_utf8_lossy(header.value);
                (
                    header.name.to_owned(),
                    value.trim_matches([' ', '\t']).to_owned(),
                )
            })
            .collect(),
    };
    if head.headers("Host").nth(1).is_some() {
        return Err(400);
    }
    let framing = framing(&head)?;
    Ok((head, framing))
}

/// Refuses anything two parsers could read differently.
fn framing(head: &Head) -> Result<Framing, u16> {
    let mut encodings = head.headers("Transfer-Encoding");
    let mut lengths = head.headers("Content-Length").peekable();
    if let Some(encoding) = encodings.next() {
        let chunked = encoding.eq_ignore_ascii_case("chunked")
            && encodings.next().is_none()
            && lengths.peek().is_none()
            && head.http11;
        return chunked.then_some(Framing::Chunked).ok_or(400);
    }
    let mut length = None;
    for value in lengths {
        if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
            return Err(400);
        }
        let value: u64 = value.parse().map_err(|_| 400_u16)?;
        if length.replace(value).is_some_and(|other| other != value) {
            return Err(400);
        }
    }
    Ok(match length {
        None | Some(0) => Framing::Empty,
        Some(length) => Framing::Length(length),
    })
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum BodyError {
    TooLarge,
    /// Badly framed, cut off or too slow.
    Invalid,
}

#[derive(Clone, Copy)]
enum State {
    Done,
    Length(u64),
    ChunkSize,
    ChunkData(u64),
    Failed,
}

pub(crate) struct Body<'a> {
    reader: &'a mut Reader,
    state: State,
    /// The client waits for `100 Continue`.
    expects_continue: bool,
    until: Deadline,
}

impl<'a> Body<'a> {
    pub fn new(
        reader: &'a mut Reader,
        framing: Framing,
        expects_continue: bool,
        until: Deadline,
    ) -> Self {
        let state = match framing {
            Framing::Empty => State::Done,
            Framing::Length(length) => State::Length(length),
            Framing::Chunked => State::ChunkSize,
        };
        Self {
            reader,
            state,
            expects_continue: expects_continue && !matches!(state, State::Done),
            until,
        }
    }

    pub fn is_finished(&self) -> bool {
        matches!(self.state, State::Done)
    }

    /// Lifts the overall deadline, for bodies streamed somewhere: only a stall
    /// ends them.
    pub fn unhurried(&mut self) {
        self.until.at = None;
    }

    /// The whole body, at most `limit` bytes.
    pub fn read_all(&mut self, limit: usize) -> Result<Zeroizing<Vec<u8>>, BodyError> {
        let expected = match self.state {
            State::Length(length) if length > limit as u64 => return Err(BodyError::TooLarge),
            State::Length(length) => length as usize,
            _ => limit,
        };
        let mut all = Zeroizing::new(Vec::with_capacity(expected.min(64 * 1024)));
        let mut chunk = Zeroizing::new([0; READ_SIZE]);
        loop {
            match self.read(&mut chunk[..]) {
                Ok(0) => return Ok(all),
                Ok(count) if all.len() + count > limit => return Err(BodyError::TooLarge),
                Ok(count) => all.extend_from_slice(&chunk[..count]),
                Err(_) => return Err(BodyError::Invalid),
            }
        }
    }

    fn step(&mut self, out: &mut [u8]) -> io::Result<usize> {
        loop {
            match self.state {
                State::Done => return Ok(0),
                State::Failed => return Err(io::ErrorKind::InvalidData.into()),
                State::Length(left) | State::ChunkData(left) => {
                    let most = usize::try_from(left).map_or(out.len(), |left| left.min(out.len()));
                    let count = self.reader.read(&mut out[..most], self.until)?;
                    if count == 0 {
                        return Err(io::ErrorKind::UnexpectedEof.into());
                    }
                    let left = left - count as u64;
                    self.state = match self.state {
                        State::Length(_) if left == 0 => State::Done,
                        State::Length(_) => State::Length(left),
                        _ if left == 0 => {
                            if !self.reader.line(0, self.until)?.is_empty() {
                                return Err(io::ErrorKind::InvalidData.into());
                            }
                            State::ChunkSize
                        }
                        _ => State::ChunkData(left),
                    };
                    return Ok(count);
                }
                State::ChunkSize => {
                    let line = self.reader.line(LONGEST_CHUNK_LINE, self.until)?;
                    let size = chunk_size(&line).ok_or(io::ErrorKind::InvalidData)?;
                    if size > 0 {
                        self.state = State::ChunkData(size);
                        continue;
                    }
                    let mut trailers = 0;
                    loop {
                        let trailer = self.reader.line(LONGEST_LINE, self.until)?;
                        if trailer.is_empty() {
                            break;
                        }
                        trailers += trailer.len() + 2;
                        if trailers > LARGEST_TRAILER {
                            return Err(io::ErrorKind::InvalidData.into());
                        }
                    }
                    self.state = State::Done;
                }
            }
        }
    }
}

fn chunk_size(line: &[u8]) -> Option<u64> {
    let digits = line.split(|&b| b == b';').next()?;
    let digits = std::str::from_utf8(digits)
        .ok()?
        .trim_end_matches([' ', '\t']);
    if !(1..=16).contains(&digits.len()) || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    u64::from_str_radix(digits, 16).ok()
}

impl Read for Body<'_> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        if std::mem::take(&mut self.expects_continue) {
            self.reader
                .stream()
                .write_all(b"HTTP/1.1 100 Continue\r\n\r\n")?;
        }
        let result = self.step(out);
        if result.is_err() {
            self.state = State::Failed;
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upload_reads_respect_stalls_and_shutdown() {
        use std::net::{Ipv4Addr, Shutdown, TcpListener};
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (stream, _) = listener.accept().unwrap();
        let control = stream.try_clone().unwrap();
        let mut reader = Reader::new(stream);
        let mut buf = [0];
        let short = Duration::from_millis(50);
        let error = reader.receive_upload(&mut buf, short).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        client.write_all(b"x").unwrap();
        assert_eq!(reader.receive_upload(&mut buf, short).unwrap(), 1);
        assert_eq!(buf, *b"x");
        std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(short);
                control.shutdown(Shutdown::Both).unwrap();
            });
            let result = reader.receive_upload(&mut buf, Duration::from_secs(5));
            match result {
                Ok(n) => assert_eq!(n, 0),
                Err(error) => assert_ne!(error.kind(), io::ErrorKind::TimedOut),
            }
        });
    }

    fn parse(text: &str) -> Result<(Head, Framing), u16> {
        parse_head(text.as_bytes())
    }

    fn get(extra: &str) -> Result<(Head, Framing), u16> {
        parse(&format!("GET /x HTTP/1.1\r\n{extra}\r\n"))
    }

    #[test]
    fn parses_a_request() {
        let (head, framing) = parse(
            "POST /api/a%20b?x=1&y=a+b%21 HTTP/1.1\r\nHost:  h:1 \r\nCookie: a=1; tr_auth = K \r\n\
             Content-Length: 3\r\n\r\n",
        )
        .unwrap();
        assert_eq!(
            (head.method.as_str(), head.path.as_str()),
            ("POST", "/api/a b")
        );
        assert_eq!(head.header("host"), Some("h:1"));
        assert_eq!(head.query_param("x").as_deref(), Some("1"));
        assert_eq!(head.query_param("y").as_deref(), Some("a b!"));
        assert_eq!(head.query_param("z"), None);
        assert_eq!(head.cookie("tr_auth"), Some("K"));
        assert_eq!(head.cookie("auth"), None);
        assert_eq!(framing, Framing::Length(3));
        assert!(head.keep_alive());
    }

    #[test]
    fn refuses_bad_heads() {
        for text in [
            "get / HTTP/1.1\r\n\r\n",
            "GET x HTTP/1.1\r\n\r\n",
            "GET http://h/ HTTP/1.1\r\n\r\n",
            "GET /%00 HTTP/1.1\r\n\r\n",
            "GET /%ff HTTP/1.1\r\n\r\n",
            "GET / HTTP/2.0\r\n\r\n",
            "GET  / HTTP/1.1\r\n\r\n",
            "GET / HTTP/1.1\r\nHost : h\r\n\r\n",
            "GET / HTTP/1.1\r\nHost: h\r\n folded\r\n\r\n",
            "GET / HTTP/1.1\r\nA: \u{1}\r\n\r\n",
            "GET / HTTP/1.1\r\nHost: a\r\nhost: b\r\n\r\n",
        ] {
            assert_eq!(parse(text).err(), Some(400), "{text:?}");
        }
        let long = format!("A: {}\r\n", "x".repeat(LONGEST_LINE));
        assert_eq!(get(&long).err(), Some(431));
        assert_eq!(get(&"A: 1\r\n".repeat(MOST_HEADERS + 1)).err(), Some(431));
        assert!(get(&"A: 1\r\n".repeat(MOST_HEADERS)).is_ok());
    }

    #[test]
    fn framing_must_be_unambiguous() {
        for headers in [
            "Content-Length: 1\r\nContent-Length: 2\r\n",
            "Content-Length: -1\r\n",
            "Content-Length: +1\r\n",
            "Content-Length: 1,1\r\n",
            "Content-Length: 99999999999999999999\r\n",
            "Content-Length: 1\r\nTransfer-Encoding: chunked\r\n",
            "Transfer-Encoding: gzip, chunked\r\n",
            "Transfer-Encoding: identity\r\n",
            "Transfer-Encoding: chunked\r\nTransfer-Encoding: chunked\r\n",
        ] {
            assert_eq!(get(headers).err(), Some(400), "{headers:?}");
        }
        assert_eq!(
            get("Content-Length: 2\r\nContent-Length: 2\r\n").unwrap().1,
            Framing::Length(2)
        );
        assert_eq!(
            get("Transfer-Encoding: Chunked\r\n").unwrap().1,
            Framing::Chunked
        );
        assert_eq!(
            parse("GET / HTTP/1.0\r\nTransfer-Encoding: chunked\r\n\r\n").err(),
            Some(400)
        );
    }

    #[test]
    fn chunk_sizes_are_hex_and_nothing_else() {
        assert_eq!(chunk_size(b"1f"), Some(31));
        assert_eq!(chunk_size(b"0;name=value"), Some(0));
        for bad in [
            "",
            "0x1f",
            "+1",
            "-1",
            " 1",
            "1 2",
            "g",
            "10000000000000000",
        ] {
            assert_eq!(chunk_size(bad.as_bytes()), None, "{bad:?}");
        }
    }

    #[test]
    fn percent_decoding() {
        assert_eq!(percent_decode("a%2Fb%zz%4").as_deref(), Some("a/b%zz%4"));
        assert_eq!(percent_decode("%C3%A9").as_deref(), Some("é"));
        assert_eq!(percent_decode("%00"), None);
    }
}
