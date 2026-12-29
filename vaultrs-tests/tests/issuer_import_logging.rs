//! The local response is a stub; the bundle is inert text, never a real key.

use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use tracing_subscriber::fmt::{format::FmtSpan, MakeWriter};
use vaultrs::client::{VaultClient, VaultClientSettingsBuilder};

const MOUNT: &str = "pki-test";
const BUDGET: Duration = Duration::from_secs(5);
const RESPONSE: &str = concat!(
    "{\"request_id\":\"stub\",\"lease_id\":\"\",\"lease_duration\":0,",
    "\"renewable\":false,\"auth\":null,\"warnings\":null,\"wrap_info\":null,",
    "\"data\":{\"imported_issuers\":[\"stub-issuer\"],",
    "\"imported_keys\":[\"stub-key\"],\"existing_issuers\":null,",
    "\"existing_keys\":null,\"mapping\":{\"stub-issuer\":\"stub-key\"}}}"
);

#[derive(Clone, Default)]
struct Capture(Arc<Mutex<Vec<u8>>>);

impl Write for Capture {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for Capture {
    type Writer = Self;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn remaining(deadline: Instant) -> io::Result<Duration> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|duration| !duration.is_zero())
        .ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "local stub timed out"))
}

fn read_some(stream: &mut TcpStream, deadline: Instant, bytes: &mut [u8]) -> io::Result<usize> {
    stream.set_read_timeout(Some(remaining(deadline)?))?;
    let count = stream.read(bytes)?;
    if count == 0 {
        return Err(invalid("request ended early"));
    }
    Ok(count)
}

fn serve_once(listener: TcpListener) -> io::Result<(String, Vec<u8>)> {
    let deadline = Instant::now() + BUDGET;
    listener.set_nonblocking(true)?;
    let mut stream = loop {
        remaining(deadline)?;
        match listener.accept() {
            Ok((stream, peer)) if peer.ip().is_loopback() => break stream,
            Ok(_) => return Err(invalid("unexpected peer")),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(5));
            }
            Err(error) => return Err(error),
        }
    };
    stream.set_nonblocking(false)?;
    let mut request = Vec::new();
    let mut buffer = [0; 512];
    let header_end = loop {
        if let Some(position) = request.windows(4).position(|part| part == b"\r\n\r\n") {
            if position + 4 > 8192 {
                return Err(invalid("headers exceeded cap"));
            }
            break position + 4;
        }
        if request.len() >= 8192 {
            return Err(invalid("headers exceeded cap"));
        }
        let count = read_some(&mut stream, deadline, &mut buffer)?;
        request.extend_from_slice(&buffer[..count]);
    };
    let headers = std::str::from_utf8(&request[..header_end])
        .map_err(|_| invalid("headers were not UTF-8"))?;
    let mut lines = headers.split("\r\n").filter(|line| !line.is_empty());
    let request_line = lines
        .next()
        .ok_or_else(|| invalid("missing request line"))?
        .to_owned();
    let mut length = None;
    for line in lines {
        let (name, value) = line
            .split_once(':')
            .ok_or_else(|| invalid("invalid header"))?;
        if [
            "x-vault-token",
            "authorization",
            "cookie",
            "transfer-encoding",
        ]
        .iter()
        .any(|expected| name.eq_ignore_ascii_case(expected))
        {
            return Err(invalid("unexpected credential or transfer header"));
        }
        if name.eq_ignore_ascii_case("content-length") {
            if length.is_some() {
                return Err(invalid("repeated content length"));
            }
            length = Some(
                value
                    .trim()
                    .parse::<usize>()
                    .map_err(|_| invalid("invalid length"))?,
            );
        }
    }
    let length = length
        .filter(|length| *length <= 2048)
        .ok_or_else(|| invalid("missing or excessive body length"))?;
    let mut body = request[header_end..].to_vec();
    if body.len() > length {
        return Err(invalid("excess request bytes"));
    }
    while body.len() < length {
        let allowed = (length - body.len()).min(buffer.len());
        let count = read_some(&mut stream, deadline, &mut buffer[..allowed])?;
        body.extend_from_slice(&buffer[..count]);
    }
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        RESPONSE.len(), RESPONSE,
    );
    stream.set_write_timeout(Some(remaining(deadline)?))?;
    stream.write_all(response.as_bytes())?;
    Ok((request_line, body))
}

fn client(base: &str) -> VaultClient {
    let mut settings = VaultClientSettingsBuilder::default()
        .address(base)
        .token("")
        .ca_certs(Vec::<String>::new())
        .identity(None)
        .verify(true)
        .version(1_u8)
        .timeout(Some(BUDGET))
        .namespace(None)
        .wrapping(false)
        .build()
        .unwrap();
    settings.proxy = None;
    let mut client = VaultClient::new(settings).unwrap();
    client.http.http = reqwest::Client::builder()
        .tls_backend_rustls()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(BUDGET)
        .http1_only()
        .tls_certs_only(Vec::new())
        .build()
        .unwrap();
    client
}

fn check_import(bundle: &str, marker: &str) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let client = client(&base);
    let capture = Capture::default();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .with_span_events(FmtSpan::NEW)
        .without_time()
        .with_ansi(false)
        .with_target(true)
        .with_writer(capture.clone())
        .finish();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (result, received) = thread::scope(|scope| {
        let server = scope.spawn(move || serve_once(listener));
        // The scoped subscriber covers actual async polling, including child spans.
        let result = tracing::subscriber::with_default(subscriber, || {
            runtime.block_on(vaultrs::pki::issuer::import(&client, MOUNT, bundle))
        });
        (result, server.join().unwrap())
    });
    let response = result.expect("normal import response failed");
    assert!(response.imported_issuers.as_deref() == Some(&["stub-issuer".to_owned()][..]));
    assert!(response.imported_keys.as_deref() == Some(&["stub-key".to_owned()][..]));
    let (request_line, body) = received.expect("local request failed");
    assert_eq!(
        request_line,
        "POST /v1/pki-test/issuers/import/bundle HTTP/1.1"
    );
    let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert!(
        body == serde_json::json!({"pem_bundle": bundle}),
        "request body changed"
    );

    let bytes = capture.0.lock().unwrap().clone();
    let output = std::str::from_utf8(&bytes).unwrap();
    let import = output
        .lines()
        .find(|line| line.contains("import{") && line.contains("vaultrs::pki::issuer: new"))
        .expect("genuine INFO import span was absent");
    assert!(
        import.contains("mount=\"pki-test\""),
        "mount observability changed"
    );
    assert!(
        output.contains("method=POST"),
        "method observability changed"
    );
    assert!(
        !output.contains("pem_bundle"),
        "bundle field reached formatted output"
    );
    assert!(
        !output.contains(marker),
        "body marker reached formatted output"
    );
    assert!(
        !output.contains("BEGIN PRIVATE KEY"),
        "private bundle reached formatted output"
    );
}

#[test]
fn issuer_import_does_not_log_bundle() {
    check_import("ORDINARY_IMPORT_BODY", "ORDINARY_IMPORT_BODY");
    check_import(
        "-----BEGIN PRIVATE KEY-----\nFAKE_IMPORT_BUNDLE_SENTINEL\n-----END PRIVATE KEY-----\n",
        "FAKE_IMPORT_BUNDLE_SENTINEL",
    );
}
