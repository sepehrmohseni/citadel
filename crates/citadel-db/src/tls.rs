//! TLS for PostgreSQL connections. MySQL uses its driver's own rustls setup (see `my.rs`).

use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, SignatureScheme};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio_postgres::tls::{ChannelBinding, TlsConnect};
use tokio_rustls::TlsConnector;

use crate::{DbError, Result, TlsMode};

fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// The client configuration for `mode`: the platform's certificate checks for `Verify` (Mozilla's
/// roots on Android, where the platform verifier needs a JVM handle), none for `Encrypt`.
pub(crate) fn client_config(mode: TlsMode) -> Result<Arc<ClientConfig>> {
    let provider = provider();
    let builder = ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .map_err(|e| DbError::Tls(e.to_string()))?;
    let config = match mode {
        TlsMode::Off => return Err(DbError::Invalid("TLS is switched off".into())),
        TlsMode::Encrypt => builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(AcceptAny(provider)))
            .with_no_client_auth(),
        TlsMode::Verify => verified(builder)?,
    };
    Ok(Arc::new(config))
}

/// Both paths compile everywhere, so either one is checked on any host.
fn verified(
    builder: rustls::ConfigBuilder<ClientConfig, rustls::WantsVerifier>,
) -> Result<ClientConfig> {
    if cfg!(target_os = "android") {
        let roots = rustls::RootCertStore {
            roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
        };
        return Ok(builder.with_root_certificates(roots).with_no_client_auth());
    }
    use rustls_platform_verifier::BuilderVerifierExt;
    Ok(builder
        .with_platform_verifier()
        .map_err(|e| DbError::Tls(e.to_string()))?
        .with_no_client_auth())
}

/// Encrypts without checking who is on the other end, like libpq's `sslmode=require`: for servers
/// with self-signed or private certificates. The handshake signature is still checked against the
/// certificate the server presented.
#[derive(Debug)]
struct AcceptAny(Arc<CryptoProvider>);

impl ServerCertVerifier for AcceptAny {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

/// tokio-postgres' TLS hook over rustls, for any stream: the SSH channel or a TCP socket.
#[derive(Clone)]
pub(crate) struct PgTls {
    config: Arc<ClientConfig>,
    name: ServerName<'static>,
}

impl PgTls {
    pub(crate) fn new(mode: TlsMode, host: &str) -> Result<Self> {
        let name = ServerName::try_from(host.trim().to_owned())
            .map_err(|_| DbError::Tls(format!("{host:?} is not a valid TLS server name")))?;
        Ok(Self {
            config: client_config(mode)?,
            name,
        })
    }
}

// No `'static` bound on `S`: rustc checks spawned futures for `Send` with every lifetime erased,
// so a `'static` bound here would make the login future of a session unusable in a task.
impl<S> TlsConnect<S> for PgTls
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    type Stream = PgTlsStream<S>;
    type Error = io::Error;
    type Future = PgTlsConnect<S>;

    fn connect(self, stream: S) -> Self::Future {
        PgTlsConnect(TlsConnector::from(self.config).connect(self.name, stream))
    }
}

pub(crate) struct PgTlsConnect<S>(tokio_rustls::Connect<S>);

impl<S: AsyncRead + AsyncWrite + Unpin> Future for PgTlsConnect<S> {
    type Output = io::Result<PgTlsStream<S>>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.0).poll(cx).map(|r| r.map(PgTlsStream))
    }
}

pub(crate) struct PgTlsStream<S>(tokio_rustls::client::TlsStream<S>);

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncRead for PgTlsStream<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_read(cx, buf)
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncWrite for PgTlsStream<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.0).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_shutdown(cx)
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> tokio_postgres::tls::TlsStream for PgTlsStream<S> {
    fn channel_binding(&self) -> ChannelBinding {
        // SCRAM without channel binding; servers accept it unless the client demands binding.
        ChannelBinding::none()
    }
}
