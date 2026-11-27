//! TLS for the VeNCrypt security types: a connection that can switch to
//! TLS mid-handshake, and the TurboVNC viewer's certificate checks
//! (`CSecurityTLS.java`).

use std::collections::VecDeque;
use std::fs;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Shutdown, TcpStream};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};

use openssl::asn1::Asn1Time;
use openssl::hash::MessageDigest;
use openssl::nid::Nid;
use openssl::ssl::{ErrorCode, Ssl, SslContext, SslMethod, SslStream, SslVersion};
use openssl::stack::Stack;
use openssl::x509::store::X509StoreBuilder;
use openssl::x509::verify::X509VerifyFlags;
use openssl::x509::{X509, X509NameRef, X509Ref, X509StoreContext, X509VerifyResult};

use crate::{ClientError, ConnectOptions, Result};

/// A connection to the server; clones share it, so one thread can read
/// while others write. Writes are never interleaved. After
/// [`Transport::start_tls`] everything goes through TLS.
///
/// The TLS session works on memory buffers ([`Wire`]): the socket is read
/// and written outside its lock, which is held only to encrypt or
/// decrypt. A reader waiting for the rest of a TLS record therefore does
/// not hold up writers (such as key events sent while a large update
/// arrives). One thread reads at a time.
#[derive(Clone)]
pub struct Stream(Arc<Inner>);

struct Inner {
    tcp: TcpStream,
    tls: Mutex<Option<SslStream<Wire>>>,
    /// Held while bytes are written to the socket, so that writes go out
    /// whole and TLS records in the order they were made. Taken before
    /// `tls`, never while holding it.
    send: Mutex<()>,
}

/// The TLS session's side of the socket: bytes read from the socket and
/// not yet decrypted, and bytes encrypted and not yet written to it.
#[derive(Default)]
struct Wire {
    incoming: VecDeque<u8>,
    outgoing: Vec<u8>,
    /// The socket reached end of stream.
    eof: bool,
}

impl Read for Wire {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.incoming.is_empty() && !self.eof {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        self.incoming.read(buf)
    }
}

impl Write for Wire {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.outgoing.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Socket reads go through a buffer of this size.
const READ_CHUNK: usize = 32 * 1024;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Stream {
    pub fn new(tcp: TcpStream) -> Self {
        Self(Arc::new(Inner {
            tcp,
            tls: Mutex::new(None),
            send: Mutex::new(()),
        }))
    }

    /// The underlying TCP connection (for socket options and addresses).
    pub fn tcp(&self) -> &TcpStream {
        &self.0.tcp
    }

    /// Closes the connection, waking a blocked reader.
    pub fn shutdown(&self) -> io::Result<()> {
        self.0.tcp.shutdown(Shutdown::Both)
    }

    fn lock(&self) -> MutexGuard<'_, Option<SslStream<Wire>>> {
        lock(&self.0.tls)
    }

    /// Writes what the TLS session has produced (for a reader: alerts,
    /// key update replies) to the socket.
    fn send_tls_output(&self) -> io::Result<()> {
        let _send = lock(&self.0.send);
        let out = match self.lock().as_mut() {
            Some(s) => std::mem::take(&mut s.get_mut().outgoing),
            None => return Ok(()),
        };
        (&self.0.tcp).write_all(&out)
    }

    /// Reads from the socket, without any lock held, into the TLS
    /// session's buffer.
    fn receive_tls_input(&self) -> io::Result<()> {
        let mut chunk = [0; READ_CHUNK];
        let n = (&self.0.tcp).read(&mut chunk)?;
        let mut tls = self.lock();
        let wire = tls.as_mut().expect("TLS started").get_mut();
        if n == 0 {
            wire.eof = true;
        }
        wire.incoming.extend(&chunk[..n]);
        Ok(())
    }
}

/// Repeats a handshake `step` (`connect` or `accept`) over `tcp` until
/// the handshake is done.
/// Nothing else uses the connection meanwhile.
fn handshake(
    tcp: &TcpStream,
    s: &mut SslStream<Wire>,
    step: impl Fn(&mut SslStream<Wire>) -> std::result::Result<(), openssl::ssl::Error>,
) -> io::Result<()> {
    let failed = |e: &dyn std::fmt::Display| io::Error::other(format!("TLS handshake failed: {e}"));
    loop {
        let result = step(s);
        // Alerts too go out before giving up.
        let out = std::mem::take(&mut s.get_mut().outgoing);
        let mut tcp = tcp;
        tcp.write_all(&out)?;
        match result {
            Ok(()) => return Ok(()),
            Err(e) if e.code() == ErrorCode::WANT_READ && !s.get_ref().eof => {
                let mut chunk = [0; READ_CHUNK];
                let n = tcp.read(&mut chunk)?;
                let wire = s.get_mut();
                if n == 0 {
                    wire.eof = true;
                }
                wire.incoming.extend(&chunk[..n]);
            }
            Err(e) => return Err(failed(&e)),
        }
    }
}

/// A byte stream the client can switch to TLS.
pub trait Transport: Read + Write {
    /// Runs the client side of a TLS handshake with `ssl` and returns the
    /// server's certificate chain, leaf first (empty when anonymous).
    fn start_tls(&mut self, ssl: Ssl) -> io::Result<Vec<X509>>;
}

impl Transport for Stream {
    fn start_tls(&mut self, ssl: Ssl) -> io::Result<Vec<X509>> {
        let mut tls = self.lock();
        assert!(tls.is_none(), "TLS started twice");
        let mut s = SslStream::new(ssl, Wire::default()).map_err(io::Error::other)?;
        handshake(&self.0.tcp, &mut s, SslStream::connect)?;
        let chain = s
            .ssl()
            .peer_cert_chain()
            .map(|c| c.iter().map(X509Ref::to_owned).collect())
            .unwrap_or_default();
        *tls = Some(s);
        Ok(chain)
    }
}

fn ssl_io_error(e: openssl::ssl::Error) -> io::Error {
    match e.into_io_error() {
        Ok(e) => e,
        Err(e) => io::Error::other(e),
    }
}

impl Read for Stream {
    /// With TLS, decrypts what has arrived; when that is not a whole
    /// record, waits for more from the socket with no lock held.
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            let mut tls = self.lock();
            let Some(s) = tls.as_mut() else {
                drop(tls);
                return (&self.0.tcp).read(buf);
            };
            let result = tls_read(s, buf);
            let has_output = !s.get_ref().outgoing.is_empty();
            drop(tls);
            if has_output {
                self.send_tls_output()?;
            }
            if let Some(n) = result? {
                return Ok(n);
            }
            self.receive_tls_input()?;
        }
    }
}

/// One `SSL_read` on what has been received: `None` if it needs more.
fn tls_read(s: &mut SslStream<Wire>, buf: &mut [u8]) -> io::Result<Option<usize>> {
    match s.ssl_read(buf) {
        Ok(n) => Ok(Some(n)),
        Err(e) if e.code() == ErrorCode::ZERO_RETURN => Ok(Some(0)),
        Err(e) if e.code() == ErrorCode::SYSCALL && e.io_error().is_none() => Ok(Some(0)),
        Err(e) if e.code() == ErrorCode::WANT_READ && s.get_ref().eof => Ok(Some(0)),
        Err(e) if e.code() == ErrorCode::WANT_READ => Ok(None),
        Err(e) => Err(ssl_io_error(e)),
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.write_all(buf)?;
        Ok(buf.len())
    }

    fn write_all(&mut self, buf: &[u8]) -> io::Result<()> {
        let _send = lock(&self.0.send);
        let mut tls = self.lock();
        let out = match tls.as_mut() {
            Some(s) => {
                s.write_all(buf)?;
                std::mem::take(&mut s.get_mut().outgoing)
            }
            None => {
                drop(tls);
                return (&self.0.tcp).write_all(buf);
            }
        };
        drop(tls);
        (&self.0.tcp).write_all(&out)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn ssl_error(e: openssl::error::ErrorStack) -> ClientError {
    ClientError::Io(io::Error::other(e))
}

/// A TLS client session: anonymous cipher suites (TLS 1.2 at most, as
/// TLS 1.3 has none), or the defaults for X.509.
pub(crate) fn new_ssl(anon: bool) -> Result<Ssl> {
    let mut b = SslContext::builder(SslMethod::tls_client()).map_err(ssl_error)?;
    if anon {
        b.set_max_proto_version(Some(SslVersion::TLS1_2))
            .map_err(ssl_error)?;
        // The TurboVNC viewer prefers ECDH over DH.
        b.set_cipher_list("aECDH+aNULL:aNULL").map_err(ssl_error)?;
        b.set_security_level(0);
    }
    Ssl::new(&b.build()).map_err(ssl_error)
}

fn not_trusted() -> ClientError {
    ClientError::NotTrusted("X.509 certificate not trusted".into())
}

fn ask(options: &ConnectOptions, question: &str) -> Result<()> {
    match options.confirm {
        Some(confirm) if confirm(question)? => Ok(()),
        _ => Err(not_trusted()),
    }
}

fn name_text(name: &X509NameRef) -> String {
    name.entries()
        .map(|e| {
            let key = e.object().nid().short_name().unwrap_or("?");
            let value = e.data().to_string().unwrap_or_default();
            format!("{key}={value}")
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn fingerprint(cert: &X509Ref) -> String {
    cert.digest(MessageDigest::sha256())
        .map(|d| {
            d.iter()
                .map(|b| format!("{b:02X}"))
                .collect::<Vec<_>>()
                .join(":")
        })
        .unwrap_or_default()
}

fn certificate_info(cert: &X509Ref) -> String {
    let serial = cert
        .serial_number()
        .to_bn()
        .and_then(|n| n.to_hex_str().map(|s| s.to_string()))
        .unwrap_or_default();
    format!(
        "  Subject: {}\n  Issuer: {}\n  Serial Number: {serial}\n  \
         Not Valid Before: {}\n  Not Valid After: {}\n  SHA-256 Fingerprint: {}",
        name_text(cert.subject_name()),
        name_text(cert.issuer_name()),
        cert.not_before(),
        cert.not_after(),
        fingerprint(cert)
    )
}

/// The certificate names `host`, as the TurboVNC viewer checks: a DNS or
/// IP subject alternative name, or without those the common name.
fn host_matches(cert: &X509Ref, host: &str) -> bool {
    let host = host.to_ascii_lowercase();
    let ip: Option<IpAddr> = host.parse().ok();
    match cert.subject_alt_names() {
        Some(sans) => sans.iter().any(|n| {
            n.dnsname().is_some_and(|d| d.eq_ignore_ascii_case(&host))
                || n.ipaddress().is_some_and(|a| match (ip, a.len()) {
                    (Some(IpAddr::V4(v4)), 4) => v4.octets() == a,
                    (Some(IpAddr::V6(v6)), 16) => v6.octets() == a,
                    _ => false,
                })
        }),
        None => cert
            .subject_name()
            .entries_by_nid(Nid::COMMONNAME)
            .any(|e| {
                e.data()
                    .to_string()
                    .is_ok_and(|cn| cn.eq_ignore_ascii_case(&host))
            }),
    }
}

fn read_certs(path: &Path) -> Vec<X509> {
    fs::read(path)
        .ok()
        .and_then(|pem| X509::stack_from_pem(&pem).ok())
        .unwrap_or_default()
}

/// Checks the server's certificate as the TurboVNC viewer does: validity
/// first, then certificates the user accepted before, the host name, and
/// the system and `x509_ca` authorities. An expired certificate, a host
/// name mismatch or an unknown authority is put to the user; a
/// certificate from an unknown authority is saved once accepted.
pub(crate) fn verify(chain: &[X509], options: &ConnectOptions) -> Result<()> {
    let leaf = chain
        .first()
        .ok_or_else(|| ClientError::NotTrusted("the server sent no certificate".into()))?;
    let info = certificate_info(leaf);
    let now = Asn1Time::days_from_now(0).map_err(ssl_error)?;
    if leaf.not_before() > now {
        return Err(ClientError::NotTrusted(format!(
            "X.509 certificate is not valid yet\n\n{info}"
        )));
    }
    if leaf.not_after() < now {
        ask(
            options,
            &format!("X.509 certificate has expired\n\n{info}\n\nDo you want to continue?"),
        )?;
    }

    let saved = options
        .saved_certs
        .as_deref()
        .map(read_certs)
        .unwrap_or_default();
    let der = leaf.to_der().map_err(ssl_error)?;
    if saved.iter().any(|c| c.to_der().is_ok_and(|d| d == der)) {
        return Ok(());
    }

    if !host_matches(leaf, &options.host) {
        ask(
            options,
            "X.509 hostname verification failed.  Do you want to continue?",
        )?;
    }

    let mut store = X509StoreBuilder::new().map_err(ssl_error)?;
    store.set_default_paths().map_err(ssl_error)?;
    // Expiry was handled above.
    store
        .set_flags(X509VerifyFlags::NO_CHECK_TIME)
        .map_err(ssl_error)?;
    if let Some(ca) = &options.x509_ca {
        for cert in read_certs(ca) {
            store.add_cert(cert).map_err(ssl_error)?;
        }
    }
    let store = store.build();
    let mut untrusted = Stack::new().map_err(ssl_error)?;
    for cert in &chain[1..] {
        untrusted.push(cert.clone()).map_err(ssl_error)?;
    }
    let mut ctx = X509StoreContext::new().map_err(ssl_error)?;
    let result = ctx
        .init(&store, leaf, &untrusted, |c| {
            c.verify_cert()?;
            Ok(c.error())
        })
        .map_err(ssl_error)?;
    if result == X509VerifyResult::OK {
        return Ok(());
    }
    let unknown_issuer = [
        2,  // X509_V_ERR_UNABLE_TO_GET_ISSUER_CERT
        18, // X509_V_ERR_DEPTH_ZERO_SELF_SIGNED_CERT
        19, // X509_V_ERR_SELF_SIGNED_CERT_IN_CHAIN
        20, // X509_V_ERR_UNABLE_TO_GET_ISSUER_CERT_LOCALLY
        21, // X509_V_ERR_UNABLE_TO_VERIFY_LEAF_SIGNATURE
    ];
    if !unknown_issuer.contains(&result.as_raw()) {
        return Err(ClientError::NotTrusted(format!(
            "X.509 certificate verification failed: {}\n\n{info}",
            result.error_string()
        )));
    }
    ask(
        options,
        &format!(
            "X.509 certificate has been signed by an unknown authority\n\n{info}\n\n\
             Do you want to save it and continue?"
        ),
    )?;
    if let Some(path) = &options.saved_certs {
        save_cert(path, leaf)?;
    }
    Ok(())
}

fn save_cert(path: &Path, cert: &X509Ref) -> Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let pem = cert.to_pem().map_err(ssl_error)?;
    fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?
        .write_all(&pem)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    use openssl::dh::Dh;

    use super::*;

    fn anon_server_ssl() -> Ssl {
        let mut b = SslContext::builder(SslMethod::tls_server()).unwrap();
        b.set_max_proto_version(Some(SslVersion::TLS1_2)).unwrap();
        b.set_tmp_dh(&Dh::get_2048_256().unwrap()).unwrap();
        b.set_cipher_list("aNULL").unwrap();
        b.set_security_level(0);
        Ssl::new(&b.build()).unwrap()
    }

    /// Reads `n` decrypted bytes on the server side.
    fn server_read(tcp: &TcpStream, s: &mut SslStream<Wire>, n: usize) -> Vec<u8> {
        let mut out = vec![0; n];
        let mut got = 0;
        while got < n {
            match s.ssl_read(&mut out[got..]) {
                Ok(k) => got += k,
                Err(e) if e.code() == ErrorCode::WANT_READ => {
                    let mut chunk = [0; 4096];
                    let k = (&mut &*tcp).read(&mut chunk).unwrap();
                    assert!(k > 0, "client closed the connection");
                    s.get_mut().incoming.extend(&chunk[..k]);
                }
                Err(e) => panic!("server read failed: {e}"),
            }
        }
        out
    }

    /// A key event sent while the reader waits for the rest of a TLS
    /// record must not wait for that record.
    #[test]
    fn writes_go_out_while_a_read_waits_for_a_record() {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (tcp, _) = listener.accept().unwrap();
            let mut s = SslStream::new(anon_server_ssl(), Wire::default()).unwrap();
            handshake(&tcp, &mut s, SslStream::accept).unwrap();
            s.write_all(b"update").unwrap();
            let record = std::mem::take(&mut s.get_mut().outgoing);
            // Part of the record now, the rest once the key arrives.
            (&tcp).write_all(&record[..8]).unwrap();
            assert_eq!(server_read(&tcp, &mut s, 3), b"key");
            (&tcp).write_all(&record[8..]).unwrap();
            // Keep the connection open until the client is done.
            let _ = (&tcp).read(&mut [0]);
        });

        let mut client = Stream::new(TcpStream::connect(addr).unwrap());
        client.start_tls(new_ssl(true).unwrap()).unwrap();
        let mut reader = client.clone();
        let read = thread::spawn(move || {
            let mut buf = [0; 16];
            let n = reader.read(&mut buf).unwrap();
            buf[..n].to_vec()
        });
        // Let the reader get the start of the record.
        thread::sleep(Duration::from_millis(200));
        let (done, written) = mpsc::channel();
        let mut writer = client.clone();
        thread::spawn(move || {
            writer.write_all(b"key").unwrap();
            let _ = done.send(());
        });
        written
            .recv_timeout(Duration::from_secs(5))
            .expect("the write waited for the reader");
        assert_eq!(read.join().unwrap(), b"update");
        client.shutdown().unwrap();
        server.join().unwrap();
    }
}
