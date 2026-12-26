//! The stream under a Postgres connection. The server says after every query
//! whether a transaction is open; tokio-postgres reads that and drops it, so
//! this reads it on the way past. Asking with a query instead would take a
//! snapshot, after which `set transaction isolation level` is refused.
//! It drops the types of a result's columns too, so those are read here as well.

use std::collections::VecDeque;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, ready};

use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _, ReadBuf};
use tokio_postgres::Socket;
use tokio_postgres::config::{SslMode, SslNegotiation};
use tokio_postgres::types::{Kind, Type};
use tokio_postgres::tls::{ChannelBinding, MakeTlsConnect, TlsConnect, TlsStream};

use crate::timeout::{DEAD_AFTER, PROBE_AFTER, REACH_WITHIN};
use crate::tls::Tls;
use crate::transaction::{Tracker, TxState};

trait Io: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> Io for T {}

/// What a connection's stream notes as it goes by, shared with the [`Pg`](super::Pg)
/// using it.
#[derive(Clone, Default)]
pub(super) struct Notes {
    pub(super) tx: Tracker,
    pub(super) types: Types,
}

/// The column types of the results a run hasn't got to yet, in order; `None`
/// between runs, when nobody asks.
#[derive(Clone, Default)]
pub(super) struct Types(Arc<Mutex<Option<VecDeque<ColumnTypes>>>>);

/// One result's, by column; `None` for a type that isn't known.
type ColumnTypes = Vec<Option<String>>;

impl Types {
    /// Notes the results from here on, or stops and forgets them.
    pub(super) fn listen(&self, on: bool) {
        *self.0.lock().expect("no panic while it's held") = on.then(VecDeque::new);
    }

    /// The next result's. Call once for each.
    pub(super) fn next(&self) -> ColumnTypes {
        self.0.lock().expect("no panic while it's held").as_mut().and_then(VecDeque::pop_front).unwrap_or_default()
    }

    #[cfg(test)]
    pub(super) fn listens(&self) -> bool {
        self.0.lock().expect("no panic while it's held").is_some()
    }

    fn note(&self, fields: &[u8]) {
        if let Some(results) = &mut *self.0.lock().expect("no panic while it's held") {
            results.push_back(column_types(fields));
        }
    }
}

/// The types in a RowDescription's body: a count, then for each column its name,
/// ending in a zero, and 18 bytes with the type's id at the sixth. What can't be
/// read has none.
fn column_types(body: &[u8]) -> ColumnTypes {
    let mut rest = body.get(2..).unwrap_or_default();
    let mut out = vec![];
    while let Some(end) = rest.iter().position(|&b| b == 0) {
        let Some((fixed, after)) = rest[end + 1..].split_first_chunk::<18>() else { break };
        out.push(type_name(u32::from_be_bytes([fixed[6], fixed[7], fixed[8], fixed[9]])));
        rest = after;
    }
    out
}

/// A built-in type's name; the id of any other means nothing without the catalog.
fn type_name(oid: u32) -> Option<String> {
    let t = Type::from_oid(oid)?;
    Some(match t.kind() {
        // `int2vector` and `oidvector` are arrays with a name of their own.
        Kind::Array(of) if t.name().starts_with('_') => format!("{}[]", of.name()),
        _ => t.name().into(),
    })
}

/// Passes bytes through, noting the transaction state in the server's messages.
pub(super) struct Tap {
    io: Box<dyn Io>,
    /// Ties a password exchange to the TLS session; taken by the one login.
    binding: Mutex<Option<ChannelBinding>>,
    messages: Messages,
    notes: Notes,
}

impl Tap {
    fn new(io: impl Io + 'static, binding: Option<ChannelBinding>, notes: Notes) -> Self {
        Self { io: Box::new(io), binding: Mutex::new(binding), messages: Messages::default(), notes }
    }
}

/// Finds the server's messages in the bytes as they come, in pieces of any size.
/// Each is a tag, a 4-byte length that counts itself, and a body.
#[derive(Default)]
struct Messages {
    /// The tag, the length and the first bytes of the body.
    head: [u8; 10],
    have: usize,
    /// Bytes of the body still to pass over.
    skip: usize,
    /// The body of a RowDescription, as far as it's here.
    fields: Vec<u8>,
}

impl Messages {
    fn body(&self) -> usize {
        (u32::from_be_bytes([self.head[1], self.head[2], self.head[3], self.head[4]]) as usize).saturating_sub(4)
    }

    /// How much of the body to look at. Only these two messages say anything
    /// about transactions, so a row costs just its header.
    fn wanted(&self) -> usize {
        if matches!(self.head[0], b'Z' | b'C') { self.body().min(5) } else { 0 }
    }

    fn read(&mut self, mut bytes: &[u8], notes: &Notes) {
        while !bytes.is_empty() {
            if self.skip > 0 {
                let n = self.skip.min(bytes.len());
                self.skip -= n;
                // One per result, so its body can be kept.
                if self.head[0] == b'T' {
                    self.fields.extend_from_slice(&bytes[..n]);
                    if self.skip == 0 {
                        notes.types.note(&std::mem::take(&mut self.fields));
                    }
                }
                bytes = &bytes[n..];
                continue;
            }
            // The header first, then what's wanted of the body.
            let need = if self.have < 5 { 5 } else { 5 + self.wanted() };
            let n = (need - self.have).min(bytes.len());
            self.head[self.have..self.have + n].copy_from_slice(&bytes[..n]);
            self.have += n;
            bytes = &bytes[n..];
            if self.have < 5 || self.have < 5 + self.wanted() {
                continue;
            }
            let (body, wanted) = (self.body(), self.wanted());
            note(self.head[0], &self.head[5..5 + wanted], &notes.tx);
            (self.have, self.skip) = (0, body - wanted);
        }
    }
}

fn note(tag: u8, body: &[u8], tx: &Tracker) {
    match (tag, body) {
        // ReadyForQuery, at the end of every run.
        (b'Z', b"I") => tx.set(TxState::AutoCommit),
        (b'Z', b"T") => tx.set(TxState::Open),
        (b'Z', b"E") => tx.set(TxState::Failed),
        // A statement completed, by its name. A script that begins one and then
        // pauses at the row cap already has something to lose. A rollback isn't
        // noted: `rollback to savepoint` has the same name as `rollback`.
        (b'C', b"BEGIN" | b"START") => tx.begin(),
        // `commit and chain` opens the next one without a word: a new clock.
        (b'C', b"COMMI") => tx.set(TxState::AutoCommit),
        _ => {}
    }
}

impl AsyncRead for Tap {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let before = buf.filled().len();
        ready!(Pin::new(&mut this.io).poll_read(cx, buf))?;
        this.messages.read(&buf.filled()[before..], &this.notes);
        Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for Tap {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.io).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_shutdown(cx)
    }
}

impl TlsStream for Tap {
    fn channel_binding(&self) -> ChannelBinding {
        self.binding.lock().ok().and_then(|mut b| b.take()).unwrap_or_else(ChannelBinding::none)
    }
}

/// Agrees on TLS with the server as `mode` says, and taps the stream either way.
/// tokio-postgres only lets a TLS connector supply the stream, so [`config`] has
/// it always call this one, which does the asking that `prefer` needs.
#[derive(Clone)]
pub(super) struct Connector {
    tls: Tls,
    mode: SslMode,
    negotiation: SslNegotiation,
    notes: Notes,
}

impl Connector {
    pub(super) fn new(tls: Tls, config: &tokio_postgres::Config, notes: Notes) -> Self {
        Self { tls, mode: config.get_ssl_mode(), negotiation: config.get_ssl_negotiation(), notes }
    }
}

/// `config`, set to leave TLS to a [`Connector`], and to notice a server that
/// can't be reached, now or later, unless it already says how. The connect
/// timeout is for each address. Only Linux has the user timeout; elsewhere the
/// system decides how long sent data may go unanswered.
pub(super) fn config(config: &tokio_postgres::Config) -> tokio_postgres::Config {
    let mut config = config.clone();
    if config.get_hosts().is_empty() {
        // A connector is only called for a host with a name.
        for addr in config.get_hostaddrs().to_vec() {
            config.host(addr.to_string());
        }
    }
    if config.get_connect_timeout().is_none() {
        config.connect_timeout(REACH_WITHIN);
    }
    if config.get_tcp_user_timeout().is_none() {
        config.tcp_user_timeout(DEAD_AFTER);
    }
    if config.get_keepalives_interval().is_none() && config.get_keepalives_retries().is_none() {
        // The probes fill the rest of `DEAD_AFTER`.
        config.keepalives_idle(PROBE_AFTER).keepalives_interval((DEAD_AFTER - PROBE_AFTER) / 3).keepalives_retries(3);
    }
    config.ssl_mode(SslMode::Require).ssl_negotiation(SslNegotiation::Direct);
    config
}

pub(super) struct Negotiate {
    tls: <Tls as MakeTlsConnect<Socket>>::TlsConnect,
    mode: SslMode,
    negotiation: SslNegotiation,
    notes: Notes,
}

type BoxError = Box<dyn std::error::Error + Send + Sync>;

impl MakeTlsConnect<Socket> for Connector {
    type Stream = Tap;
    type TlsConnect = Negotiate;
    type Error = BoxError;

    fn make_tls_connect(&mut self, domain: &str) -> Result<Negotiate, BoxError> {
        let tls = MakeTlsConnect::<Socket>::make_tls_connect(&mut self.tls, domain)?;
        Ok(Negotiate { tls, mode: self.mode, negotiation: self.negotiation, notes: self.notes.clone() })
    }
}

/// `SSLRequest`: its length and its code.
const SSL_REQUEST: [u8; 8] = [0, 0, 0, 8, 0x04, 0xd2, 0x16, 0x2f];

impl TlsConnect<Socket> for Negotiate {
    type Stream = Tap;
    type Error = BoxError;
    type Future = Pin<Box<dyn Future<Output = Result<Tap, BoxError>> + Send>>;

    fn connect(self, mut socket: Socket) -> Self::Future {
        Box::pin(async move {
            if self.mode == SslMode::Disable {
                return Ok(Tap::new(socket, None, self.notes));
            }
            if self.negotiation == SslNegotiation::Postgres {
                socket.write_all(&SSL_REQUEST).await?;
                if socket.read_u8().await? != b'S' {
                    return match self.mode {
                        SslMode::Prefer => Ok(Tap::new(socket, None, self.notes)),
                        _ => Err("server does not support TLS".into()),
                    };
                }
            }
            let stream = self.tls.connect(socket).await?;
            let binding = stream.channel_binding();
            Ok(Tap::new(stream, Some(binding), self.notes))
        })
    }
}

/// The socket file when `config` connects through one, which has no TLS. An
/// address given for the host wins over it.
#[cfg(unix)]
pub(super) fn unix_socket(config: &tokio_postgres::Config) -> Option<std::path::PathBuf> {
    if !config.get_hostaddrs().is_empty() {
        return None;
    }
    match config.get_hosts() {
        [tokio_postgres::config::Host::Unix(dir), ..] => Some(dir.join(format!(".s.PGSQL.{}", config.get_ports().first().unwrap_or(&5432)))),
        _ => None,
    }
}

#[cfg(unix)]
pub(super) async fn connect_unix(path: &std::path::Path, notes: Notes) -> io::Result<Tap> {
    Ok(Tap::new(tokio::net::UnixStream::connect(path).await?, None, notes))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn message(tag: u8, body: &[u8]) -> Vec<u8> {
        [&[tag][..], &(body.len() as u32 + 4).to_be_bytes(), body].concat()
    }

    #[cfg(unix)]
    #[test]
    fn a_unix_socket_cant_give_the_tls_asked_for() {
        let connect = |url: &str| crate::query::RT.block_on(crate::Pg::connect_url(url)).err().unwrap();
        let socket = "host=/nonexistent user=x";
        assert!(connect(&format!("{socket} sslmode=require")).contains("does not support TLS"));
        assert!(!connect(&format!("{socket} sslmode=prefer")).contains("TLS"), "it tries the socket");
        assert!(unix_socket(&socket.parse().unwrap()).is_some());
        assert!(unix_socket(&format!("{socket} hostaddr=127.0.0.1").parse().unwrap()).is_none(), "the address wins");
    }

    #[test]
    fn a_url_keeps_its_own_timeouts() {
        let of = |url: &str| {
            let c = config(&url.parse().unwrap());
            (c.get_connect_timeout().copied(), c.get_tcp_user_timeout().copied(), c.get_keepalives_idle())
        };
        let s = Duration::from_secs;
        assert_eq!(of("host=x connect_timeout=3 tcp_user_timeout=4000 keepalives_idle=5 keepalives_interval=6"), (Some(s(3)), Some(s(4)), s(5)));
        assert_eq!(of("host=x"), (Some(REACH_WITHIN), Some(DEAD_AFTER), PROBE_AFTER));
    }

    #[test]
    fn reads_the_state_however_the_bytes_are_split() {
        // A row whose text looks like the message that matters.
        let row = message(b'D', b"\0\x01\0\0\0\x07xZ\0\0\0\x05E");
        let run = |parts: &[(u8, &[u8])]| parts.iter().flat_map(|(t, b)| message(*t, b)).collect::<Vec<u8>>();
        let cases = [
            ([row.clone(), run(&[(b'C', b"SELECT 1\0"), (b'Z', b"I")])].concat(), TxState::AutoCommit),
            ([run(&[(b'C', b"BEGIN\0"), (b'n', b""), (b'Z', b"T")]), row.clone()].concat(), TxState::Open),
            (run(&[(b'C', b"BEGIN\0"), (b'E', b"SERROR\0\0"), (b'Z', b"E")]), TxState::Failed),
            // Not finished: the begin alone counts.
            ([run(&[(b'C', b"START TRANSACTION\0")]), row].concat(), TxState::Open),
            (run(&[(b'C', b"BEGIN\0"), (b'C', b"COMMIT\0"), (b'Z', b"T")]), TxState::Open),
            // Undoing part of it leaves it open.
            (run(&[(b'C', b"BEGIN\0"), (b'C', b"ROLLBACK\0")]), TxState::Open),
        ];
        for (bytes, state) in cases {
            for size in 1..=bytes.len() {
                let (notes, mut messages) = (Notes::default(), Messages::default());
                bytes.chunks(size).for_each(|piece| messages.read(piece, &notes));
                assert_eq!(notes.tx.get().state, state, "in pieces of {size}: {bytes:?}");
            }
        }
    }

    #[test]
    fn arrays_are_named_after_their_elements_unless_they_have_a_name() {
        let named = [1005, 22, 1028, 30].map(|oid| type_name(oid).unwrap());
        assert_eq!(named, ["int2[]", "int2vector", "oid[]", "oidvector"]);
    }

    #[test]
    fn reads_each_results_types_however_the_bytes_are_split() {
        let field = |name: &str, oid: u32| [name.as_bytes(), &[0; 7], &oid.to_be_bytes(), &[0; 8]].concat();
        let int_and_array = [&[0, 2][..], &field("id", 23), &field("tags", 1009)].concat();
        // An id past the built-in ones: an enum, say.
        let own = [&[0, 1][..], &field("mood", 16_400)].concat();
        let bytes = [
            message(b'T', &int_and_array), message(b'D', b"\0\x01\0\0\0\x02xT"), message(b'C', b"SELECT 1\0"),
            message(b'T', &own), message(b'T', &[0, 0]), message(b'Z', b"I"),
        ].concat();
        for size in 1..=bytes.len() {
            let (notes, mut messages) = (Notes::default(), Messages::default());
            messages.read(&message(b'T', &own), &notes);
            notes.types.listen(true);
            bytes.chunks(size).for_each(|piece| messages.read(piece, &notes));
            assert_eq!(notes.types.next(), [Some("int4".to_string()), Some("text[]".into())], "in pieces of {size}");
            assert_eq!([notes.types.next(), notes.types.next()], [vec![None], vec![]]);
            notes.types.listen(false);
            assert_eq!(notes.types.next(), []);
        }
    }
}
