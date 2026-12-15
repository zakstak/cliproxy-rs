//! The Postgres connection behind `storage.postgres-dsn`: libpq/pgx DSN rules on top of
//! tokio-postgres, TLS through rustls, and one worker thread that owns the
//! connection. Callers queue jobs to it, so none depends on the caller's runtime flavour.

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use futures_util::future::BoxFuture;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio_postgres::config::SslMode;
use tokio_postgres::tls::{ChannelBinding, MakeTlsConnect, TlsConnect};
use tokio_postgres::{Client, Socket};

/// A job may not hold the worker longer than this; the connection is then replaced.
const JOB_TIMEOUT: Duration = Duration::from_secs(60);

/// Keys pgx consumes that tokio-postgres takes as they are. `dbname` stands for pgx's
/// `database`.
const NATIVE_KEYS: &[&str] = &[
    "user",
    "password",
    "dbname",
    "options",
    "application_name",
    "sslnegotiation",
    "host",
    "port",
    "connect_timeout",
    "target_session_attrs",
    "channel_binding",
];

/// pgx `notRuntimeParams` (and pgx.ParseConfig's own keys) tokio-postgres cannot
/// express; dropped with a warning.
// ponytail: no .pgpass, service files, Kerberos, encrypted keys or protocol bounds.
const UNSUPPORTED_KEYS: &[&str] = &[
    "passfile",
    "sslpassword",
    "sslsni",
    "krbspn",
    "krbsrvname",
    "service",
    "servicefile",
    "min_protocol_version",
    "max_protocol_version",
    "statement_cache_capacity",
    "description_cache_capacity",
    "default_query_exec_mode",
];

/// Keys handled here because tokio-postgres knows only disable/prefer/require.
const TLS_KEYS: &[&str] = &["sslmode", "sslrootcert", "sslcert", "sslkey"];

/// pgx `sslmode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TlsMode {
    Disable,
    Allow,
    Prefer,
    Require,
    VerifyCa,
    VerifyFull,
}

#[derive(Debug, Default, Clone)]
struct TlsFiles {
    mode: Option<String>,
    root_cert: Option<String>,
    cert: Option<String>,
    key: Option<String>,
}

impl TlsFiles {
    fn set(&mut self, key: &str, value: String) {
        match key {
            "sslmode" => self.mode = Some(value),
            "sslrootcert" => self.root_cert = Some(value),
            "sslcert" => self.cert = Some(value),
            _ => self.key = Some(value),
        }
    }
}

/// A parsed `storage.postgres-dsn`.
#[derive(Clone)]
pub(crate) struct Dsn {
    config: tokio_postgres::Config,
    tls: Tls,
}

impl std::fmt::Debug for Dsn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never the password.
        f.debug_struct("Dsn")
            .field("hosts", &self.config.get_hosts())
            .field("ports", &self.config.get_ports())
            .field("user", &self.config.get_user())
            .field("dbname", &self.config.get_dbname())
            .field("ssl_mode", &self.config.get_ssl_mode())
            .field("verify", &self.tls.verify)
            .field("verify_hostname", &self.tls.verify_hostname)
            .finish()
    }
}

/// One `options` argument: PostgreSQL's `pg_split_opts` splits on `isspace()` and
/// lets `\` escape the next character.
fn escape_option(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if matches!(c, '\\' | ' ' | '\t' | '\n' | '\r' | '\x0b' | '\x0c') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// Percent-encodes all but unreserved characters (tokio-postgres decodes only `%XX`).
fn percent_encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// libpq keyword/value pairs: `key = value`, values optionally single-quoted, `\`
/// escaping the next character.
fn keyword_pairs(dsn: &str) -> Result<Vec<(String, String)>> {
    let mut pairs = Vec::new();
    let mut chars = dsn.chars().peekable();
    loop {
        while chars.next_if(|c| c.is_whitespace()).is_some() {}
        if chars.peek().is_none() {
            return Ok(pairs);
        }
        let mut key = String::new();
        while let Some(c) = chars.next_if(|c| *c != '=' && !c.is_whitespace()) {
            key.push(c);
        }
        while chars.next_if(|c| c.is_whitespace()).is_some() {}
        if chars.next() != Some('=') {
            bail!("invalid dsn: missing \"=\" after {key:?}");
        }
        while chars.next_if(|c| c.is_whitespace()).is_some() {}
        let mut value = String::new();
        if chars.next_if_eq(&'\'').is_some() {
            loop {
                match chars.next() {
                    Some('\\') => value.extend(chars.next()),
                    Some('\'') => break,
                    Some(c) => value.push(c),
                    None => bail!("invalid dsn: unterminated quoted string in connection info string"),
                }
            }
        } else {
            while let Some(c) = chars.next_if(|c| !c.is_whitespace()) {
                if c == '\\' {
                    value.extend(chars.next());
                } else {
                    value.push(c);
                }
            }
        }
        pairs.push((key, value));
    }
}

fn quote(value: &str) -> String {
    format!("'{}'", value.replace('\\', "\\\\").replace('\'', "\\'"))
}

/// pgx `defaultHost`: the first existing socket directory, else localhost.
fn default_host() -> String {
    ["/var/run/postgresql", "/private/tmp", "/tmp"]
        .into_iter()
        .find(|dir| std::path::Path::new(dir).exists())
        .unwrap_or("localhost")
        .to_owned()
}

impl Dsn {
    /// pgx `ParseConfig`: URL or keyword/value form, `PG*` environment defaults, and
    /// `sslmode` defaulting to `prefer`.
    // ponytail: no .pgpass, PGSERVICE or multi-host fallback configs; keys pgx turns
    // into runtime parameters are dropped with a warning.
    pub(crate) fn parse(raw: &str, env: &dyn Fn(&str) -> Option<String>) -> Result<Dsn> {
        let raw = raw.trim();
        let mut tls = TlsFiles::default();
        // pgx sends every other key to the server as a startup parameter (`search_path`
        // picks the tables when storage.postgres-schema is unset); here they travel as `-c`.
        let mut runtime: Vec<(String, String)> = Vec::new();
        let mut keep = |key: &str, value: String| -> bool {
            if TLS_KEYS.contains(&key) {
                tls.set(key, value);
                false
            } else if NATIVE_KEYS.contains(&key) {
                true
            } else if UNSUPPORTED_KEYS.contains(&key) {
                tracing::warn!(key, "postgres history: ignoring unsupported connection parameter");
                false
            } else {
                runtime.push((key.to_owned(), value));
                false
            }
        };
        let canonical = |key: String| if key == "database" { "dbname".to_owned() } else { key };
        let stripped = if raw.starts_with("postgres://") || raw.starts_with("postgresql://") {
            let (base, query) = raw.split_once('?').unwrap_or((raw, ""));
            // pgx: Go's `url.Query()` decoding (`+` is a space), first value per key.
            let mut seen: Vec<String> = Vec::new();
            let mut kept: Vec<String> = Vec::new();
            for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
                let key = canonical(key.into_owned());
                if seen.contains(&key) {
                    continue;
                }
                seen.push(key.clone());
                if keep(&key, value.clone().into_owned()) {
                    kept.push(format!("{key}={}", percent_encode(&value)));
                }
            }
            if kept.is_empty() {
                base.to_owned()
            } else {
                format!("{base}?{}", kept.join("&"))
            }
        } else {
            // pgx: the last value per key.
            let mut pairs: Vec<(String, String)> = Vec::new();
            for (key, value) in keyword_pairs(raw)? {
                let key = canonical(key);
                match pairs.iter_mut().find(|(k, _)| *k == key) {
                    Some(pair) => pair.1 = value,
                    None => pairs.push((key, value)),
                }
            }
            pairs
                .into_iter()
                .filter_map(|(key, value)| keep(&key, value.clone()).then(|| format!("{key}={}", quote(&value))))
                .collect::<Vec<_>>()
                .join(" ")
        };
        let mut config: tokio_postgres::Config = stripped.parse().map_err(|e| anyhow!("cannot parse dsn: {e}"))?;
        let env = |key: &str| env(key).filter(|v| !v.is_empty());
        if config.get_options().is_none()
            && let Some(options) = env("PGOPTIONS")
        {
            config.options(options);
        }
        if config.get_application_name().is_none()
            && let Some(name) = env("PGAPPNAME")
        {
            config.application_name(name);
        }
        if !runtime.is_empty() {
            let mut options = config.get_options().unwrap_or_default().to_owned();
            // The server drops a final unescaped `\`; keep it from escaping our separator.
            let trailing = options.len() - options.trim_end_matches('\\').len();
            if trailing % 2 == 1 {
                options.pop();
            }
            for (key, value) in &runtime {
                if !options.is_empty() {
                    options.push(' ');
                }
                options.push_str(&format!("-c {}={}", escape_option(key), escape_option(value)));
            }
            config.options(options);
        }
        if config.get_hosts().is_empty() {
            let hosts = env("PGHOST").unwrap_or_else(default_host);
            for host in hosts.split(',') {
                config.host(host);
            }
        }
        if config.get_ports().is_empty()
            && let Some(port) = env("PGPORT")
        {
            config.port(port.parse().map_err(|_| anyhow!("cannot parse dsn: invalid port"))?);
        }
        if config.get_user().is_none()
            && let Some(user) = env("PGUSER").or_else(|| env("USER")).or_else(|| env("LOGNAME"))
        {
            config.user(user);
        }
        if config.get_password().is_none()
            && let Some(password) = env("PGPASSWORD")
        {
            config.password(password);
        }
        if config.get_dbname().is_none()
            && let Some(dbname) = env("PGDATABASE")
        {
            config.dbname(dbname);
        }
        if config.get_connect_timeout().is_none()
            && let Some(secs) = env("PGCONNECT_TIMEOUT")
                .and_then(|v| v.parse::<u64>().ok())
                .filter(|s| *s > 0)
        {
            config.connect_timeout(Duration::from_secs(secs));
        }
        for (key, var) in [
            ("sslmode", "PGSSLMODE"),
            ("sslrootcert", "PGSSLROOTCERT"),
            ("sslcert", "PGSSLCERT"),
            ("sslkey", "PGSSLKEY"),
        ] {
            let unset = match key {
                "sslmode" => tls.mode.is_none(),
                "sslrootcert" => tls.root_cert.is_none(),
                "sslcert" => tls.cert.is_none(),
                _ => tls.key.is_none(),
            };
            if unset && let Some(value) = env(var) {
                tls.set(key, value);
            }
        }
        let mode = match tls.mode.as_deref().unwrap_or("prefer") {
            "disable" => TlsMode::Disable,
            "allow" => TlsMode::Allow,
            "prefer" => TlsMode::Prefer,
            "require" => TlsMode::Require,
            "verify-ca" => TlsMode::VerifyCa,
            "verify-full" => TlsMode::VerifyFull,
            _ => bail!("cannot parse dsn: sslmode is invalid"),
        };
        // pgx: no TLS over Unix sockets.
        let unix_only = config
            .get_hosts()
            .iter()
            .all(|h| matches!(h, tokio_postgres::config::Host::Unix(_)));
        let root_cert = tls.root_cert.filter(|p| !p.is_empty()).map(PathBuf::from);
        // pgx: `require` with a root certificate verifies like `verify-ca`.
        let verify = matches!(mode, TlsMode::VerifyCa | TlsMode::VerifyFull)
            || (mode == TlsMode::Require && root_cert.is_some());
        config.ssl_mode(match mode {
            _ if unix_only => SslMode::Disable,
            TlsMode::Disable => SslMode::Disable,
            // ponytail: `allow` tries TLS first, as `prefer` does.
            TlsMode::Allow | TlsMode::Prefer => SslMode::Prefer,
            TlsMode::Require | TlsMode::VerifyCa | TlsMode::VerifyFull => SslMode::Require,
        });
        let tls = Tls::new(
            verify,
            mode == TlsMode::VerifyFull,
            root_cert,
            tls.cert.filter(|p| !p.is_empty()).map(PathBuf::from),
            tls.key.filter(|p| !p.is_empty()).map(PathBuf::from),
        )?;
        Ok(Dsn { config, tls })
    }

    async fn connect(&self) -> Result<Client> {
        let (client, connection) = self
            .config
            .connect(self.tls.clone())
            .await
            .map_err(|e| anyhow!("{}", error_text(&e)))?;
        tokio::spawn(async move {
            if let Err(error) = connection.await {
                tracing::warn!("postgres history: connection closed: {error}");
            }
        });
        Ok(client)
    }
}

/// pgx `PgError.Error()` for server errors (tokio-postgres hides the message behind
/// `source()`), the client error text otherwise.
pub(crate) fn error_text(error: &tokio_postgres::Error) -> String {
    match error.as_db_error() {
        Some(db) => format!("{}: {} (SQLSTATE {})", db.severity(), db.message(), db.code().code()),
        None => error.to_string(),
    }
}

/// rustls for tokio-postgres (pgx's `tls.Config` per `sslmode`): the system roots plus
/// `sslrootcert`; `verify` checks the chain, `verify_hostname` the server's name too.
#[derive(Clone)]
struct Tls {
    config: Arc<rustls::ClientConfig>,
    verify: bool,
    verify_hostname: bool,
}

impl Tls {
    fn new(
        verify: bool,
        verify_hostname: bool,
        root_cert: Option<PathBuf>,
        cert: Option<PathBuf>,
        key: Option<PathBuf>,
    ) -> Result<Self> {
        let mut roots = (*crate::net::tls::system_roots()).clone();
        if let Some(root) = &root_cert {
            let pem = std::fs::read(root).map_err(|e| anyhow!("unable to read CA file: {e}"))?;
            let certs = crate::net::tls::pem_certificates(&pem).map_err(|e| anyhow!("unable to read CA file: {e}"))?;
            if certs.is_empty() {
                bail!("unable to read CA file: no certificates");
            }
            for cert in certs {
                roots.add(cert).map_err(|e| anyhow!("unable to read CA file: {e}"))?;
            }
        }
        let roots = Arc::new(roots);
        let builder = rustls::ClientConfig::builder_with_provider(crate::net::tls::provider())
            .with_safe_default_protocol_versions()
            .map_err(|e| anyhow!("{e}"))?;
        let builder = match (verify, verify_hostname) {
            (false, _) => builder
                .dangerous()
                .with_custom_certificate_verifier(crate::net::tls::AcceptAnyCertificate::new()),
            (true, false) => builder.dangerous().with_custom_certificate_verifier(
                crate::net::tls::VerifyChainOnly::new(roots).map_err(|e| anyhow!("{e}"))?,
            ),
            (true, true) => builder
                .dangerous()
                .with_custom_certificate_verifier(LibpqNames::new(roots).map_err(|e| anyhow!("{e}"))?),
        };
        let config = match (&cert, &key) {
            (Some(cert), Some(key)) => {
                let chain = std::fs::read(cert)
                    .map_err(|e| e.to_string())
                    .and_then(|pem| crate::net::tls::pem_certificates(&pem))
                    .map_err(|e| anyhow!("unable to read cert: {e}"))?;
                let key = std::fs::read(key)
                    .map_err(|e| e.to_string())
                    .and_then(|pem| crate::net::tls::pem_private_key(&pem))
                    .map_err(|e| anyhow!("unable to read key: {e}"))?;
                // Any key the listener takes, P-521 included (net::tls::certified_key).
                let resolver = crate::net::tls::client_cert_resolver(chain, key)
                    .map_err(|e| anyhow!("unable to read key: {e}"))?;
                builder.with_client_cert_resolver(resolver)
            }
            _ => builder.with_no_client_auth(),
        };
        Ok(Self {
            config: Arc::new(config),
            verify,
            verify_hostname: verify && verify_hostname,
        })
    }
}

/// `verify-full`: the chain as webpki verifies it, and libpq's name rule
/// (https://www.postgresql.org/docs/current/libpq-ssl.html): a DNS host matches the
/// certificate's dNSName SANs (a leading `*` covers one label), or its Common Name when
/// it has none; an IP host matches iPAddress SANs, or, without any, a dNSName SAN or the
/// Common Name written as that address. webpki checks SANs only, so its verdict stands
/// unless it rejected just the name.
#[derive(Debug)]
struct LibpqNames(Arc<rustls::client::WebPkiServerVerifier>);

impl LibpqNames {
    fn new(roots: Arc<rustls::RootCertStore>) -> Result<Arc<Self>, rustls::Error> {
        let inner = rustls::client::WebPkiServerVerifier::builder_with_provider(roots, crate::net::tls::provider())
            .build()
            .map_err(|e| rustls::Error::General(e.to_string()))?;
        Ok(Arc::new(Self(inner)))
    }
}

/// libpq `wildcard_certificate_match` and plain names, ASCII case-insensitively.
fn libpq_name_matches(pattern: &str, host: &str) -> bool {
    if !pattern.starts_with('*') {
        return pattern.eq_ignore_ascii_case(host);
    }
    // libpq: only `*.` plus a non-empty suffix is a wildcard, and it stands for exactly
    // one non-empty label. Any other pattern starting with `*` matches nothing.
    let Some(suffix) = pattern.strip_prefix('*').filter(|s| s.len() >= 2 && s.starts_with('.')) else {
        return false;
    };
    host.len() > suffix.len()
        && host.is_char_boundary(host.len() - suffix.len())
        && host[host.len() - suffix.len()..].eq_ignore_ascii_case(suffix)
        && !host[..host.len() - suffix.len()].contains('.')
}

/// Whether libpq would accept `cert` for `host` after webpki found no matching SAN.
fn libpq_fallback_matches(cert: &[u8], host: &rustls::pki_types::ServerName<'_>) -> bool {
    use x509_parser::extensions::GeneralName;
    let Ok((_, parsed)) = x509_parser::parse_x509_certificate(cert) else {
        return false;
    };
    let (mut dns, mut ips) = (Vec::new(), 0usize);
    if let Ok(Some(san)) = parsed.subject_alternative_name() {
        for name in &san.value.general_names {
            match name {
                GeneralName::DNSName(name) => dns.push(*name),
                GeneralName::IPAddress(_) => ips += 1,
                _ => {}
            }
        }
    }
    let common_names = || {
        parsed
            .subject()
            .iter_common_name()
            .filter_map(|cn| cn.as_str().ok())
            .collect::<Vec<_>>()
    };
    match host {
        rustls::pki_types::ServerName::DnsName(name) => {
            // A certificate with dNSName SANs is judged by them alone (webpki did).
            dns.is_empty() && common_names().iter().any(|cn| libpq_name_matches(cn, name.as_ref()))
        }
        rustls::pki_types::ServerName::IpAddress(ip) => {
            let text = std::net::IpAddr::from(*ip).to_string();
            ips == 0
                && (dns.iter().any(|name| name.eq_ignore_ascii_case(&text))
                    || common_names().iter().any(|cn| cn.eq_ignore_ascii_case(&text)))
        }
        _ => false,
    }
}

impl rustls::client::danger::ServerCertVerifier for LibpqNames {
    fn verify_server_cert(
        &self,
        end_entity: &rustls::pki_types::CertificateDer<'_>,
        intermediates: &[rustls::pki_types::CertificateDer<'_>],
        server_name: &rustls::pki_types::ServerName<'_>,
        ocsp: &[u8],
        now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        match self
            .0
            .verify_server_cert(end_entity, intermediates, server_name, ocsp, now)
        {
            // webpki checks the chain before the name: only the name failed.
            Err(rustls::Error::InvalidCertificate(
                rustls::CertificateError::NotValidForName | rustls::CertificateError::NotValidForNameContext { .. },
            )) if libpq_fallback_matches(end_entity, server_name) => {
                Ok(rustls::client::danger::ServerCertVerified::assertion())
            }
            other => other,
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        self.0.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        self.0.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.0.supported_verify_schemes()
    }
}

impl MakeTlsConnect<Socket> for Tls {
    type Stream = TlsStream;
    type TlsConnect = TlsConnector;
    type Error = rustls::Error;

    fn make_tls_connect(&mut self, domain: &str) -> Result<TlsConnector, Self::Error> {
        Ok(TlsConnector {
            connector: tokio_rustls::TlsConnector::from(self.config.clone()),
            name: crate::net::tls::server_name(domain)?,
        })
    }
}

struct TlsConnector {
    connector: tokio_rustls::TlsConnector,
    name: rustls::pki_types::ServerName<'static>,
}

impl TlsConnect<Socket> for TlsConnector {
    type Stream = TlsStream;
    type Error = Box<dyn std::error::Error + Send + Sync>;
    type Future = BoxFuture<'static, Result<TlsStream, Self::Error>>;

    fn connect(self, socket: Socket) -> Self::Future {
        Box::pin(async move {
            let stream = self.connector.connect(self.name, socket).await?;
            Ok(TlsStream(stream))
        })
    }
}

struct TlsStream(tokio_rustls::client::TlsStream<Socket>);

impl AsyncRead for TlsStream {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.0).poll_read(cx, buf)
    }
}

impl AsyncWrite for TlsStream {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.0).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.0).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.0).poll_shutdown(cx)
    }
}

impl tokio_postgres::tls::TlsStream for TlsStream {
    fn channel_binding(&self) -> ChannelBinding {
        // ponytail: no tls-server-end-point binding, so SCRAM-SHA-256-PLUS is not offered.
        ChannelBinding::none()
    }
}

type Job = Box<dyn FnOnce(Result<Arc<Client>>) -> BoxFuture<'static, ()> + Send>;

/// The worker owning the connection; jobs run one at a time, in order.
#[derive(Clone)]
pub(crate) struct Pg {
    jobs: tokio::sync::mpsc::UnboundedSender<Job>,
}

impl Pg {
    /// Starts the worker; the connection opens with the first job and reopens after it
    /// closes (Go's `database/sql` pool).
    pub(crate) fn start(dsn: Dsn) -> Result<Pg> {
        let (jobs, mut queue) = tokio::sync::mpsc::unbounded_channel::<Job>();
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
        std::thread::Builder::new()
            .name("postgres-history".into())
            .spawn(move || {
                runtime.block_on(async move {
                    let mut client: Option<Arc<Client>> = None;
                    while let Some(job) = queue.recv().await {
                        let current = match client.as_ref().filter(|c| !c.is_closed()) {
                            Some(c) => Ok(c.clone()),
                            None => match dsn.connect().await {
                                Ok(c) => {
                                    let c = Arc::new(c);
                                    client = Some(c.clone());
                                    Ok(c)
                                }
                                Err(e) => {
                                    client = None;
                                    Err(e)
                                }
                            },
                        };
                        if tokio::time::timeout(JOB_TIMEOUT, job(current)).await.is_err() {
                            client = None;
                        }
                    }
                });
            })?;
        Ok(Pg { jobs })
    }

    /// Queues `f` without waiting for it.
    pub(crate) fn submit<F, Fut>(&self, f: F)
    where
        F: FnOnce(Result<Arc<Client>>) -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let _ = self.jobs.send(Box::new(move |client| Box::pin(f(client))));
    }

    pub(crate) async fn run<T, F, Fut>(&self, f: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(Arc<Client>) -> Fut + Send + 'static,
        Fut: Future<Output = Result<T>> + Send + 'static,
    {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.submit(move |client| async move {
            // Go's expired context never starts its statement: a caller that gave up
            // while this waited in the queue must not write stale data later.
            if tx.is_closed() {
                return;
            }
            let result = match client {
                Ok(client) => f(client).await,
                Err(error) => Err(error),
            };
            let _ = tx.send(result);
        });
        rx.await
            .unwrap_or_else(|_| Err(anyhow!("postgres history: request abandoned (timeout or shutdown)")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio_postgres::config::Host;

    /// A CA (written to a file) and a server for one leaf it issued, with these SANs
    /// (DNS names or addresses) and this Common Name: (CA path, server address).
    async fn named_server(dir: &std::path::Path, sans: &[&str], cn: &str) -> (PathBuf, std::net::SocketAddr) {
        use rcgen::{BasicConstraints, CertificateParams, DnType, IsCa, KeyPair};
        let ca_key = KeyPair::generate().unwrap();
        let mut ca = CertificateParams::new(Vec::<String>::new()).unwrap();
        ca.distinguished_name.push(DnType::CommonName, "pg test CA");
        ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let ca_cert = ca.self_signed(&ca_key).unwrap();
        let issuer = rcgen::Issuer::new(ca, ca_key);
        let leaf_key = KeyPair::generate().unwrap();
        let mut leaf = CertificateParams::new(sans.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>()).unwrap();
        leaf.distinguished_name = rcgen::DistinguishedName::new();
        leaf.distinguished_name.push(DnType::CommonName, cn);
        let leaf_cert = leaf.signed_by(&leaf_key, &issuer).unwrap();
        let ca_path = dir.join(format!("ca-{cn}-{}.pem", sans.join("-")).replace('*', "star"));
        std::fs::write(&ca_path, ca_cert.pem()).unwrap();
        let config = rustls::ServerConfig::builder_with_provider(crate::net::tls::provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![leaf_cert.der().clone()],
                rustls::pki_types::PrivateKeyDer::Pkcs8(leaf_key.serialize_der().into()),
            )
            .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    if let Ok(mut tls) = acceptor.accept(tcp).await {
                        let mut buf = [0u8; 16];
                        let _ = tokio::io::AsyncReadExt::read(&mut tls, &mut buf).await;
                    }
                });
            }
        });
        (ca_path, addr)
    }

    /// Whether a `verify-full` connection to `addr` as `host` completes its handshake.
    async fn verify_full(ca: &std::path::Path, addr: std::net::SocketAddr, host: &str) -> bool {
        let tls = Tls::new(true, true, Some(ca.to_owned()), None, None).unwrap();
        let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        tokio_rustls::TlsConnector::from(tls.config.clone())
            .connect(crate::net::tls::server_name(host).unwrap(), tcp)
            .await
            .is_ok()
    }

    /// libpq `wildcard_certificate_match`: only `*.` plus a non-empty suffix is a
    /// wildcard, standing for exactly one non-empty label.
    #[test]
    fn wildcards_follow_libpq() {
        assert!(libpq_name_matches("*.pg.test", "db.pg.test"));
        assert!(libpq_name_matches("*.PG.test", "DB.pg.TEST"));
        assert!(!libpq_name_matches("*.pg.test", "a.db.pg.test"), "one label only");
        assert!(!libpq_name_matches("*.pg.test", ".pg.test"), "the label is not empty");
        assert!(!libpq_name_matches("*.pg.test", "pg.test"));
        assert!(!libpq_name_matches("*", "db"), "a bare star matches nothing");
        assert!(!libpq_name_matches("*", "localhost"));
        assert!(!libpq_name_matches("*.", "db."));
        assert!(!libpq_name_matches("*test", "mytest"), "only `*.` is a wildcard");
        assert!(
            !libpq_name_matches("*.ab", "\u{e9}\u{e9}"),
            "no panic off a char boundary"
        );
        assert!(libpq_name_matches("db.test", "DB.TEST"));
    }

    /// `verify-full` follows libpq's name rule over a trusted chain: a certificate
    /// without dNSName SANs is matched by its Common Name (a leading `*.` covering one
    /// label), one with dNSName SANs by them alone; an address host matches iPAddress
    /// SANs, or the Common Name without any. An untrusted chain fails whatever the name.
    #[tokio::test]
    async fn verify_full_follows_libpq_names() {
        let dir = std::env::temp_dir().join(format!("cpa-pg-names-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (ca, addr) = named_server(&dir, &[], "db.test").await;
        assert!(verify_full(&ca, addr, "db.test").await, "CN-only certificate");
        assert!(verify_full(&ca, addr, "DB.Test").await, "case-insensitive");
        assert!(!verify_full(&ca, addr, "other.test").await, "CN mismatch");

        let (ca, addr) = named_server(&dir, &["san.test"], "db.test").await;
        assert!(verify_full(&ca, addr, "san.test").await, "SAN");
        assert!(!verify_full(&ca, addr, "db.test").await, "a SAN hides the CN");

        let (ca, addr) = named_server(&dir, &[], "*.pg.test").await;
        assert!(verify_full(&ca, addr, "db.pg.test").await, "wildcard CN");
        assert!(!verify_full(&ca, addr, "a.db.pg.test").await, "one label only");

        let (ca, addr) = named_server(&dir, &[], "127.0.0.1").await;
        assert!(verify_full(&ca, addr, "127.0.0.1").await, "address in the CN");
        let (ca, addr) = named_server(&dir, &["127.0.0.2"], "127.0.0.1").await;
        assert!(
            !verify_full(&ca, addr, "127.0.0.1").await,
            "an iPAddress SAN hides the CN"
        );

        // A CN-only certificate from a CA the client does not trust.
        let (_, addr) = named_server(&dir, &[], "db.test").await;
        let (other_ca, _) = named_server(&dir, &[], "unused.test").await;
        assert!(!verify_full(&other_ca, addr, "db.test").await, "untrusted chain");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `sslcert`/`sslkey` with an ECDSA P-521 key (which ring cannot sign with)
    /// authenticate the TLS handshake to a server that requires and checks them.
    #[tokio::test]
    async fn a_p521_client_key_authenticates_over_tls() {
        let dir = std::env::temp_dir().join(format!("cpa-pg-p521-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (cert, pkcs8, _, _) = crate::net::tls::testing::p521_certificate();
        let (cert_path, key_path) = (dir.join("client.crt"), dir.join("client.key"));
        std::fs::write(&cert_path, &cert).unwrap();
        std::fs::write(&key_path, pkcs8).unwrap();
        let (addr, mut presented) = crate::net::tls::testing::p521_mtls_server().await;
        // `require`: no server verification, as libpq's sslmode=require.
        let tls = Tls::new(false, false, None, Some(cert_path), Some(key_path)).unwrap();
        let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        let _stream = tokio_rustls::TlsConnector::from(tls.config.clone())
            .connect(crate::net::tls::server_name("127.0.0.1").unwrap(), tcp)
            .await
            .unwrap();
        let chain = presented.recv().await.unwrap();
        assert_eq!(chain, crate::net::tls::pem_certificates(cert.as_bytes()).unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn no_env(_: &str) -> Option<String> {
        None
    }

    #[test]
    fn keyword_values_follow_libpq_quoting() {
        let pairs = keyword_pairs(r"host=db  port = 5433 password='a b\'c\\d' dbname=x\ y").unwrap();
        assert_eq!(
            pairs,
            vec![
                ("host".into(), "db".into()),
                ("port".into(), "5433".into()),
                ("password".into(), r"a b'c\d".into()),
                ("dbname".into(), "x y".into()),
            ]
        );
        assert!(keyword_pairs("host").is_err());
        assert!(keyword_pairs("password='open").is_err());
    }

    #[test]
    fn postgres_sslmode_enforces_certificate_and_hostname_policy() {
        let dsn = Dsn::parse("host=db user=u password=p sslmode=verify-full", &no_env).unwrap();
        assert_eq!(dsn.config.get_ssl_mode(), SslMode::Require);
        assert!(dsn.tls.verify && dsn.tls.verify_hostname);
        let dsn = Dsn::parse(
            "postgres://u:p@db:5433/app?sslmode=verify-ca&application_name=x",
            &no_env,
        )
        .unwrap();
        assert_eq!(dsn.config.get_ssl_mode(), SslMode::Require);
        assert!(dsn.tls.verify && !dsn.tls.verify_hostname);
        assert_eq!(dsn.config.get_ports(), &[5433]);
        assert_eq!(dsn.config.get_application_name(), Some("x"));
        let dsn = Dsn::parse("postgresql://u@db/app?sslmode=require", &no_env).unwrap();
        assert_eq!(dsn.config.get_ssl_mode(), SslMode::Require);
        assert!(!dsn.tls.verify);
        // The default is pgx's `prefer`, without verification.
        let dsn = Dsn::parse("host=db user=u", &no_env).unwrap();
        assert_eq!(dsn.config.get_ssl_mode(), SslMode::Prefer);
        assert!(!dsn.tls.verify);
        let dsn = Dsn::parse("host=db user=u sslmode=disable", &no_env).unwrap();
        assert_eq!(dsn.config.get_ssl_mode(), SslMode::Disable);
        assert!(Dsn::parse("host=db sslmode=bogus", &no_env).is_err());
        // Unix sockets never use TLS.
        let dsn = Dsn::parse("host=/run/postgresql user=u sslmode=require", &no_env).unwrap();
        assert_eq!(dsn.config.get_ssl_mode(), SslMode::Disable);
    }

    #[test]
    fn postgres_connection_parameters_preserve_application_settings() {
        let dsn = Dsn::parse(
            r"host=db user=u options='-c work_mem=4MB' search_path='a b,c\\d' statement_cache_capacity=0",
            &no_env,
        )
        .unwrap();
        assert_eq!(
            dsn.config.get_options(),
            Some(r"-c work_mem=4MB -c search_path=a\ b,c\\d"),
            "pgx's own keys are consumed, the rest reach the server"
        );
        let dsn = Dsn::parse("postgres://u@db/app?search_path=tenant&database=other", &no_env).unwrap();
        assert_eq!(dsn.config.get_options(), Some("-c search_path=tenant"));
        assert_eq!(dsn.config.get_dbname(), Some("other"));
        // PGOPTIONS only when the DSN has no options.
        let env = |key: &str| (key == "PGOPTIONS").then(|| "-c statement_timeout=5s".to_owned());
        let dsn = Dsn::parse("host=db search_path=t", &env).unwrap();
        assert_eq!(
            dsn.config.get_options(),
            Some("-c statement_timeout=5s -c search_path=t")
        );
        // URL queries: Go's decoding (`+` is a space) and the first value per key.
        let dsn = Dsn::parse(
            "postgres://u@db/app?search_path=tenant+one&search_path=public&application_name=a%2Bb+c&application_name=x",
            &no_env,
        )
        .unwrap();
        assert_eq!(dsn.config.get_options(), Some(r"-c search_path=tenant\ one"));
        assert_eq!(dsn.config.get_application_name(), Some("a+b c"));
        // Keyword form: the last value per key, hosts included.
        let dsn = Dsn::parse("host=a host=b search_path=x search_path=y", &no_env).unwrap();
        assert_eq!(dsn.config.get_hosts(), &[Host::Tcp("b".into())]);
        assert_eq!(dsn.config.get_options(), Some("-c search_path=y"));
        // Every separator the server splits on is escaped.
        let dsn = Dsn::parse("host=db search_path='a\tb\nc\x0bd'", &no_env).unwrap();
        assert_eq!(dsn.config.get_options(), Some("-c search_path=a\\\tb\\\nc\\\x0bd"));
        // A dangling `\` in the given options (dropped by the server) cannot swallow the
        // separator before the added arguments. libpq quoting: `\\` is one backslash.
        let dsn = Dsn::parse(r"host=db options='-c x=1\\' search_path=t", &no_env).unwrap();
        assert_eq!(dsn.config.get_options(), Some("-c x=1 -c search_path=t"));
        let dsn = Dsn::parse(r"host=db options='-c x=1\\\\' search_path=t", &no_env).unwrap();
        assert_eq!(dsn.config.get_options(), Some(r"-c x=1\\ -c search_path=t"));
    }

    #[test]
    fn environment_fills_only_what_the_dsn_leaves_out() {
        let env = |key: &str| match key {
            "PGHOST" => Some("envhost".to_owned()),
            "PGPORT" => Some("6000".to_owned()),
            "PGUSER" => Some("envuser".to_owned()),
            "PGDATABASE" => Some("envdb".to_owned()),
            "PGSSLMODE" => Some("disable".to_owned()),
            _ => None,
        };
        let dsn = Dsn::parse("user=dsnuser", &env).unwrap();
        assert_eq!(dsn.config.get_hosts(), &[Host::Tcp("envhost".into())]);
        assert_eq!(dsn.config.get_ports(), &[6000]);
        assert_eq!(dsn.config.get_user(), Some("dsnuser"));
        assert_eq!(dsn.config.get_dbname(), Some("envdb"));
        assert_eq!(dsn.config.get_ssl_mode(), SslMode::Disable);
        // Unknown pgx keys do not fail the parse.
        assert!(Dsn::parse("host=db user=u pool_max_conns=4", &no_env).is_ok());
        // The debug form never shows the password.
        let dsn = Dsn::parse("postgres://u:s3cr3t@db/app", &no_env).unwrap();
        assert!(!format!("{dsn:?}").contains("s3cr3t"));
    }
}
